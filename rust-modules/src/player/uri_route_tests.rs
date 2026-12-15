//! L2 conformance for the URI route lane (plan v5 D7/D8): the same start → seek →
//! track → end → stop sequence against both engines — the feed through the host
//! sink/clocksink rig the pump tests use, the URI play through a scripted fake
//! transport — asserting the SHARED facts both must publish. Plus the lane's own
//! contracts: one handoff at confirmed − 1.5 s, the confirmed-only reporter
//! position, a seek refusal that abandons the spinner, exhaustive teardown, and
//! the opaque-surface bit (plan v6 E1).
//!
//! DEVICE NOTE: `DefaultTransport` is `UnavailableTransport` in every host build,
//! so the production wiring (adapter slot, teardown drive) is exercised here only
//! to the extent a refused registration allows; the sequencing itself is proven
//! against the fake, exactly as the core session's tests prove theirs.

use super::adapter::{PlayerAdapter, Session};
use super::shared::PlaybackState;
use super::uri::session::{
    SessionState, UriSession, LOAD_TIMEOUT_MS, PLAY_TIMEOUT_MS, SEEK_TIMEOUT_MS,
};
use super::uri::tracks::TrackMapError;
use super::uri_route::{
    choose_backend, choose_backend_at_os, parked_which, poll_uri_release, surface_bound,
    switch_audio_uri, uri_now_ms, uri_preflight_input, uri_surface_bound, BackendChoice, UriGlue,
    UriPlayback, UriPumpOutcome,
};
use super::{SHARED, TX};
use nj_base::task::MainThread;
use nj_platform::tv::uri::{
    ExportedWindow, Inbound, RequestId, RuntimeReason, SessionId, Shape, SinkExportedWindow,
    TransportError, UriMedia,
};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

type Log = Rc<RefCell<Vec<String>>>;

fn new_log() -> Log {
    Rc::new(RefCell::new(Vec::new()))
}

/// A scripted bus: register auto-answers, every call is recorded (also into the
/// shared order log), inbound messages are queued by the test, close proves its
/// release. Modelled on `player::uri::session`'s own test fake.
#[derive(Default)]
struct FakeMedia {
    sent: Vec<(u64, String, String)>,
    inbound: VecDeque<(u64, String, String)>,
    released_sessions: Vec<u64>,
    next_session: u64,
    fail_seek: bool,
    /// Refuse every native-text `selectTrack` on the spot (synchronous).
    fail_native_text: bool,
    /// Refuse every `setSubtitleEnable` on the spot (synchronous).
    fail_subtitle_enable: bool,
    /// How many native-text commands were refused by the two flags above.
    native_text_calls: Cell<u32>,
    log: Option<Log>,
    /// Release only after this many transport polls since close (0 = immediate).
    release_after_polls: u32,
    polls_since_close: Cell<u32>,
    closed: Cell<bool>,
}

impl FakeMedia {
    fn queue(&mut self, request: u64, method: &str, payload: &str) {
        self.inbound.push_back((request, method.into(), payload.into()));
    }
    fn request_of(&self, method: &str) -> u64 {
        self.sent
            .iter()
            .rev()
            .find(|(_, m, _)| m == method)
            .map(|(r, _, _)| *r)
            .expect("call sent")
    }
    fn note(&self, what: &str) {
        if let Some(log) = &self.log {
            log.borrow_mut().push(what.to_string());
        }
    }
}

impl UriMedia for FakeMedia {
    fn register(&mut self, _shape: Shape) -> Result<SessionId, TransportError> {
        self.next_session += 1;
        self.queue(0, "register", "");
        Ok(SessionId(self.next_session))
    }
    fn call(
        &mut self,
        _session: SessionId,
        request: RequestId,
        method: &str,
        payload: &str,
    ) -> Result<(), TransportError> {
        if self.fail_seek && method == "seek" {
            return Err(TransportError::Gone);
        }
        if (self.fail_native_text && method == "selectTrack")
            || (self.fail_subtitle_enable && method == "setSubtitleEnable")
        {
            self.native_text_calls
                .set(self.native_text_calls.get().saturating_add(1));
            return Err(TransportError::Gone);
        }
        self.note(&format!("call:{method}"));
        self.sent.push((request.0, method.into(), payload.into()));
        Ok(())
    }
    fn poll(&mut self, _session: SessionId) -> Vec<Inbound> {
        if self.closed.get() {
            self.polls_since_close
                .set(self.polls_since_close.get().saturating_add(1));
        }
        self.inbound
            .drain(..)
            .map(|(request, method, payload)| Inbound {
                request: RequestId(request),
                method,
                payload,
                bus_ok: true,
            })
            .collect()
    }
    fn close(&mut self, session: SessionId) {
        self.note("close");
        if self.release_after_polls == 0 {
            self.released_sessions.push(session.0);
        } else {
            self.closed.set(true);
        }
    }
    fn released(&self, session: SessionId) -> bool {
        self.released_sessions.contains(&session.0)
            || (self.release_after_polls > 0
                && self.polls_since_close.get() >= self.release_after_polls)
    }
}

#[derive(Default)]
struct FakeWindow {
    id: Option<String>,
    log: Option<Log>,
}

impl FakeWindow {
    fn note(&self, what: &str) {
        if let Some(log) = &self.log {
            log.borrow_mut().push(what.to_string());
        }
    }
}

impl ExportedWindow for FakeWindow {
    fn create(&mut self, _mt: &MainThread) -> Option<String> {
        self.note("window-create");
        self.id = Some("win-1".into());
        self.id.clone()
    }
    fn place(&mut self, _mt: &MainThread, _coded: Option<(u32, u32)>) -> i32 {
        1
    }
    fn release(&mut self, _mt: &MainThread) {
        self.note("window-release");
        self.id = None;
    }
    fn window_id(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

type TestSession = UriSession<FakeMedia, FakeWindow>;

fn mt() -> MainThread {
    // SAFETY: test-only token, the pattern player/mod.rs's own tests use; the fake
    // window ignores it and no sink is reached.
    unsafe { MainThread::assume() }
}

fn reset_shared() {
    SHARED.reset_session();
    TX.reset();
    SHARED.desired_audio_idx.store(-1, Relaxed);
    // The PGS overlay is process-global like the sidecar: no test may inherit
    // a previous test's source (or its render ordinal).
    super::uri::pgs::stop();
    super::uri::text_fetch::cancel_pending();
    SHARED.desired_sub_idx.store(-1, Relaxed);
    // Process-global route/quarantine state a panicked or failed test could
    // strand: a claim left `Prepared`/`Applying` or a sealed URI quarantine
    // would otherwise leak into every later case in this binary and fail
    // them for reasons unrelated to their own code. Both go back to their
    // idle facts here, so no case has to remember to clean up after itself.
    super::uri::session::reset_quarantine_for_test();
    crate::route::reset_player_control_for_test(&crate::route::PlaybackSession::IDLE);
}

/// The event-log length now, so a test can read only the lines it emits (the
/// pattern the auth discovery tests use; tests hold the serial lock).
fn eventlog_len() -> u64 {
    std::fs::metadata(nj_base::eventlog::events_log())
        .map(|m| m.len())
        .unwrap_or(0)
}

fn eventlog_tail_from(before: u64) -> String {
    std::fs::read(nj_base::eventlog::events_log())
        .ok()
        .filter(|b| b.len() as u64 >= before)
        .map(|b| String::from_utf8_lossy(&b[before as usize..]).into_owned())
        .unwrap_or_default()
}

fn begun(duration_ns: i64, log: Option<Log>) -> TestSession {
    begun_with_resume(duration_ns, None, log)
}

fn begun_with_resume(duration_ns: i64, resume_ms: Option<u64>, log: Option<Log>) -> TestSession {
    let mut session = UriSession::new(
        FakeMedia {
            log: log.clone(),
            ..FakeMedia::default()
        },
        FakeWindow {
            log,
            ..FakeWindow::default()
        },
    );
    session.begin(
        "http://tv.local:8096/Videos/x/stream.mkv?static=true&ApiKey=t".into(),
        "app",
        None,
        resume_ms,
        duration_ns,
        "mkv",
        "hevc",
        2,
        0,
        None,
        0,
    );
    session
}

fn pump(
    ps: &mut crate::route::PlaybackSession,
    session: &mut TestSession,
    glue: &mut UriGlue,
    now: u64,
) -> UriPumpOutcome {
    super::uri_route::uri_pump(ps, session, glue, &mt(), now)
}

/// Drive a begun session to Playing with a confirmed 5000 ms sample, through the
/// URI pump (the lane's own frame function, not the session's bare poll).
fn playing_session(duration_ns: i64) -> (crate::route::PlaybackSession, TestSession, UriGlue) {
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun(duration_ns, None);
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    assert_eq!(session.state(), SessionState::WindowReady, "window made, load sent");
    let load = session.client_mut().transport().request_of("load");
    session
        .client_mut()
        .transport()
        .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
    pump(&mut ps, &mut session, &mut glue, 11);
    // Play waits for audioInfo (and one pump past it, for the glue settle).
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 12);
    pump(&mut ps, &mut session, &mut glue, 13);
    let play = session.client_mut().transport().request_of("play");
    session
        .client_mut()
        .transport()
        .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 20);
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 21);
    assert_eq!(session.state(), SessionState::Playing);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"currentTime":5000,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 22);
    assert_eq!(session.clock().confirmed_ms(), Some(5_000));
    (ps, session, glue)
}

fn queue_tracks(session: &mut TestSession, source: &str, audio_info: &str) {
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(sub, "subscribe", source);
    session.client_mut().transport().queue(sub, "subscribe", audio_info);
}

#[test]
fn uri_play_publishes_the_shared_clock() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun(90_000_000_000, None);
    let mut glue = UriGlue::default();
    // Duration comes from the route runtime at begin — never from currentTime.
    assert_eq!(SHARED.duration_ns.load(Relaxed), 90_000_000_000);
    assert!(!SHARED.seen_frame.load(Relaxed), "no plane bound yet");
    pump(&mut ps, &mut session, &mut glue, 10);
    // A successful window place binds the plane — it is not a picture. Picture
    // evidence (`seen_frame`) waits for the first accepted sample in Playing;
    // VideoInfo is size evidence only (the core's own test pins both).
    assert!(!SHARED.seen_frame.load(Relaxed), "window placed: plane bound, no picture yet");
    let load = session.client_mut().transport().request_of("load");
    session
        .client_mut()
        .transport()
        .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
    pump(&mut ps, &mut session, &mut glue, 11);
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 12);
    pump(&mut ps, &mut session, &mut glue, 13);
    let play = session.client_mut().transport().request_of("play");
    session
        .client_mut()
        .transport()
        .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 20);
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"videoInfo":{"width":1920,"height":1080}}"#);
    pump(&mut ps, &mut session, &mut glue, 21);
    assert!(
        !SHARED.seen_frame.load(Relaxed),
        "playing + VideoInfo, still no accepted sample: no picture evidence"
    );
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"currentTime":5000,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 22);
    assert!(
        SHARED.seen_frame.load(Relaxed),
        "the first accepted sample in Playing presents"
    );
    assert_eq!(SHARED.playpos_ns.load(Relaxed), 5_000_000_000);
    assert_eq!(
        SHARED.pb_state.load(Relaxed),
        PlaybackState::Playing as u8,
        "the pump publishes the derived state the HUD renders from"
    );
}

#[test]
fn report_pos_is_confirmed_never_interpolated() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    assert_eq!(SHARED.report_pos_ns.load(Relaxed), 5_000_000_000);
    // 1.5 s with no fresh sample: the display clock interpolates to 6.5 s while
    // the reported position stays exactly on the last confirmed sample.
    pump(&mut ps, &mut session, &mut glue, 22 + 1_500);
    assert_eq!(SHARED.playpos_ns.load(Relaxed), 6_500_000_000, "display interpolates");
    assert_eq!(
        SHARED.report_pos_ns.load(Relaxed),
        5_000_000_000,
        "Jellyfin hears the sample, never the interpolation"
    );
}

#[test]
fn teardown_unloads_a_live_uri_session_on_every_return() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    // (a) The stop sequence itself: unload sent, bus session closed, only then the
    // window destroyed — on the drive teardown performs. (A real stop also goes
    // through `engine::teardown_uri`, which calls exactly this.)
    let log = new_log();
    let base = uri_now_ms();
    let mut session = begun(90_000_000_000, Some(log.clone()));
    // Rebase the session's clock onto the real monotonic the release poll uses.
    let _ = base;
    let token = mt();
    let _ = session.poll(10, &token);
    let load = session.client_mut().transport().request_of("load");
    session
        .client_mut()
        .transport()
        .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
    let _ = session.poll(11, &token);
    session.stop(uri_now_ms());
    assert!(poll_uri_release(&mut session, &token, uri_now_ms()), "immediate release settles in one poll");
    assert_eq!(session.state(), SessionState::Released);
    assert!(!session.window_live(), "window destroyed after release");
    let order = log.borrow().clone();
    let at = |what: &str| order.iter().position(|x| x == what).unwrap_or(usize::MAX);
    assert!(at("call:unload") < at("close"), "unload precedes unregister: {order:?}");
    assert!(at("close") < at("window-release"), "destroy only after Released: {order:?}");

    // (b) The adapter slot: a real stop through `stop_bufferfeed` empties a live
    // Uri arm (it must not read as "no engine, nothing to close").
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    let mut pa = PlayerAdapter::new(mt());
    let mut prod: UriPlayback = UriSession::new(
        nj_platform::tv::uri::DefaultTransport::default(),
        SinkExportedWindow::new(),
    );
    prod.begin(
        "http://tv.local:8096/Videos/x/stream.mkv".into(),
        "app",
        None,
        None,
        90_000_000_000,
        "mkv",
        "hevc",
        0,
        0,
        None,
        uri_now_ms(),
    );
    let ticket = crate::route::begin_route_start().expect("mint a start transaction");
    assert!(crate::route::prepare_route_start(ticket));
    let attempt = crate::route::claim_route_start_attempt(ticket).expect("claim it");
    pa.install_session(Session::Uri {
        attempt,
        session: prod,
        glue: UriGlue::default(),
    });
    assert!(pa.is_live() && pa.is_uri() && pa.which() == Some(super::uri_route::Which::Uri));
    crate::player::stop_bufferfeed(&mut ps, &mut pa);
    assert!(!pa.is_live(), "the stop emptied the Uri slot");
    assert_eq!(pa.which(), None);
}

/// BACK must not sleep on the main thread for the bus release: the teardown
/// path polls exactly once and returns while the release is still owed, the
/// window stays live (never destroyed before the release), and a later frame's
/// poll completes the settle — only then is the window destroyed.
#[test]
fn teardown_does_not_block_on_the_release() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let log = new_log();
    let mut session = UriSession::new(
        FakeMedia {
            release_after_polls: 3,
            log: Some(log.clone()),
            ..FakeMedia::default()
        },
        FakeWindow {
            log: Some(log.clone()),
            ..FakeWindow::default()
        },
    );
    session.begin(
        "http://tv.local:8096/Videos/x/stream.mkv?static=true&ApiKey=t".into(),
        "app",
        None,
        None,
        90_000_000_000,
        "mkv",
        "hevc",
        2,
        0,
        None,
        0,
    );
    let token = mt();
    let _ = session.poll(10, &token);
    assert!(session.window_live(), "premise: window bound");
    let load = session.client_mut().transport().request_of("load");
    session
        .client_mut()
        .transport()
        .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
    let _ = session.poll(11, &token);

    session.stop(20);
    // The one poll teardown makes: it returns (no loop, no sleep) with the
    // release still owed, and the window is untouched.
    assert!(
        !poll_uri_release(&mut session, &token, 21),
        "one poll is not blocked on the delayed release"
    );
    assert!(session.window_live(), "window never destroyed before the release");
    assert!(
        !log.borrow().iter().any(|l| l == "window-release"),
        "no destroy while the release is pending: {:?}",
        log.borrow()
    );

    // Later frames finish it; only the settle destroys the window, after close.
    let mut done = false;
    for now in 22..40 {
        if poll_uri_release(&mut session, &token, now) {
            done = true;
            break;
        }
    }
    assert!(done, "the release completes on a later frame's poll");
    assert_eq!(session.state(), SessionState::Released);
    assert!(!session.window_live(), "destroyed by the settle, after the release");
    let order = log.borrow().clone();
    let at = |what: &str| order.iter().position(|x| x == what).unwrap_or(usize::MAX);
    assert!(at("close") < at("window-release"), "destroy only after release: {order:?}");
}

#[test]
fn no_second_uri_offer_after_a_handoff() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    crate::route::set_url(&mut ps, "http://tv.local:8096/Videos/x/stream.mkv?static=true");
    crate::route::set_uri_frozen_for_test(&mut ps, true);
    assert!(!crate::route::uri_spent(&ps));
    crate::route::mark_uri_spent(&mut ps);
    assert_eq!(
        choose_backend(&ps),
        BackendChoice::Feed,
        "a spent handoff is never offered URI again"
    );
    // The composition the choice signs off: a clean direct play on a proven
    // firmware passes preflight (host device facts are 0, so the OS version is a
    // parameter here rather than the boot probe's).
    let mut clean = crate::route::PlaybackSession::default();
    crate::route::set_url(&mut clean, "http://tv.local:8096/Videos/x/stream.mkv?static=true");
    crate::route::set_uri_frozen_for_test(&mut clean, true);
    let input = uri_preflight_input(&clean, "http://tv.local:8096/Videos/x/stream.mkv?static=true", 10, 3);
    assert!(input.opt_in && input.direct_play_original && input.origin_tv_trusted);
    assert_eq!(input.container, "mkv");
    assert_eq!(
        super::uri::preflight::check(&input),
        Ok(()),
        "the composed facts permit (the empty codec defaults to a decodable declaration)"
    );
}

#[test]
fn a_quarantined_engine_never_starts_uri() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::uri::session::reset_quarantine_for_test();
    super::uri::session::seal_quarantine_for_test();
    let mut ps = crate::route::PlaybackSession::default();
    crate::route::set_url(&mut ps, "http://tv.local:8096/Videos/x/stream.mkv?static=true");
    crate::route::set_uri_frozen_for_test(&mut ps, true);
    let before = eventlog_len();
    let choice = choose_backend(&ps);
    // Unseal before asserting (and before any other test can run): the seal
    // is process-wide and must not leak out of this test.
    super::uri::session::reset_quarantine_for_test();
    assert_eq!(
        choice,
        BackendChoice::Feed,
        "a quarantined engine is never offered URI: the feed plays directly"
    );
    let tail = eventlog_tail_from(before);
    assert!(
        tail.contains("uri: declined (quarantined)"),
        "the T1 decline line names the quarantine: {tail:?}"
    );
}

/// A convertible Profile 7 file (EL present, HDR10 base, CCID 6): the shape the
/// feed path converts to single-layer 8.1 and the URI gate used to refuse outright.
fn p7_dovi() -> crate::metadata::Dovi {
    crate::metadata::Dovi {
        present: true,
        profile: 7,
        bl_compat: 6,
        el_present: true,
        bl_present: true,
        rpu_present: true,
        ..crate::metadata::Dovi::NONE
    }
}

/// A single-layer Profile 8.1 file: its base layer IS HDR10 and the TV's demuxer
/// carries the DV where the firmware evidence says so — the policy must not move it.
fn p8_dovi() -> crate::metadata::Dovi {
    crate::metadata::Dovi {
        present: true,
        profile: 8,
        bl_compat: 1,
        bl_present: true,
        rpu_present: true,
        ..crate::metadata::Dovi::NONE
    }
}

/// An opted-in direct-play session carrying `dovi`, with the frozen DV policy the
/// resolve would have installed (`tv_player` selects it).
fn dv_policy_session(dovi: crate::metadata::Dovi, tv_player: bool) -> crate::route::PlaybackSession {
    let mut ps = crate::route::PlaybackSession::default();
    crate::route::set_url(&mut ps, "http://tv.local:8096/Videos/x/stream.mkv?static=true");
    crate::route::set_uri_frozen_for_test(&mut ps, true);
    crate::route::set_dv_policy_frozen_for_test(
        &mut ps,
        if tv_player {
            crate::catalog::session::DvPolicy::TvPlayer
        } else {
            crate::catalog::session::DvPolicy::AppPlayer
        },
    );
    assert!(
        crate::route::set_stream_declaration_for_test(
            &mut ps,
            "hevc",
            "eac3",
            23.976,
            dovi,
            false,
            nj_platform::devcaps::dv::DvCapability::Supported,
        ),
        "premise: the declared stream is installed"
    );
    ps
}

/// The default policy is today's behaviour: a Profile 7 file declines to the feed,
/// which converts it and shows the Dolby Vision, and the Info gate line says the TV
/// player would have shown HDR10 instead.
#[test]
fn dv_p7_with_app_policy_declines_to_feed() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::uri::session::reset_quarantine_for_test();
    let ps = dv_policy_session(p7_dovi(), false);
    let url = crate::route::url(&ps);
    let input = uri_preflight_input(&ps, &url, 10, 3);
    assert!(
        input.opt_in && input.dolby_vision.is_some_and(|dv| dv.profile7_convertible) && !input.dv_tv_player,
        "premise: opted-in convertible P7 under the app-player policy: {input:?}"
    );
    assert_eq!(
        super::uri::preflight::check(&input),
        Err(super::uri::preflight::Decline::DolbyVision)
    );
    assert_eq!(
        choose_backend_at_os(&ps, 10, 3),
        BackendChoice::Feed,
        "the app-player policy keeps the Profile 7 play on the feed"
    );
    let line = super::engine_badge::gate_reason_phrase(super::uri::preflight::Decline::DolbyVision);
    assert!(
        line.contains("app's player") && line.contains("HDR10"),
        "the Info line names the direction of the loss: {line}"
    );
    assert_eq!(super::engine_badge::dv_hdr10_line_for(false, true), None, "no live-TV note on a feed play");
}

/// The TV-player policy is the honest fallback, chosen: the same file is offered to
/// the TV's player, where the picture is HDR10 — and the Info line on that live play
/// says so, instead of the loss passing silently.
#[test]
fn dv_p7_with_tv_policy_plays_uri() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::uri::session::reset_quarantine_for_test();
    let ps = dv_policy_session(p7_dovi(), true);
    let url = crate::route::url(&ps);
    let input = uri_preflight_input(&ps, &url, 10, 3);
    assert!(
        input.dv_tv_player && input.dolby_vision.is_some_and(|dv| dv.profile7_convertible),
        "premise: convertible P7 under the TV-player policy: {input:?}"
    );
    assert_eq!(super::uri::preflight::check(&input), Ok(()));
    assert_eq!(
        choose_backend_at_os(&ps, 10, 3),
        BackendChoice::Uri,
        "the TV-player policy admits the Profile 7 play to the TV's player"
    );
    let note = super::engine_badge::dv_hdr10_line_for(true, p7_dovi().converts_to_p81())
        .expect("the live TV play carries the HDR10 note");
    assert!(note.contains("HDR10"), "the Info line names the picture that will show: {note}");
}

/// Profile 8 is not the policy's business: admitted wherever the TV demuxer carries
/// it (MKV from webOS 10.3) under either policy, declined where it does not, and
/// never carrying the HDR10 note — its picture on the TV's player IS Dolby Vision.
#[test]
fn dv_p8_unchanged() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::uri::session::reset_quarantine_for_test();
    for tv_player in [false, true] {
        let ps = dv_policy_session(p8_dovi(), tv_player);
        assert_eq!(
            choose_backend_at_os(&ps, 10, 3),
            BackendChoice::Uri,
            "P8 MKV on webOS 10.3 plays on the TV under either policy (tv={tv_player})"
        );
        assert_eq!(
            choose_backend_at_os(&ps, 10, 2),
            BackendChoice::Feed,
            "P8 MKV before webOS 10.3 still declines under either policy (tv={tv_player})"
        );
        assert_eq!(
            super::engine_badge::dv_hdr10_line_for(tv_player, p8_dovi().converts_to_p81()),
            None,
            "no HDR10 note for a Profile 8 play"
        );
    }
}

const SUB_ITEM: &str = "0123456789abcdef0123456789abcdef";
const SUB_SOURCE: &str = "fedcba9876543210fedcba9876543210";

/// A session whose selected EMBEDDED subtitle is `index`/`codec`, on a direct-play
/// URL naming the item and media source the subtitle endpoint is built from.
fn embedded_sub_session(index: i64, codec: &str) -> crate::route::PlaybackSession {
    let mut ps = crate::route::PlaybackSession::default();
    crate::route::set_url(
        &mut ps,
        &format!(
            "http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"
        ),
    );
    crate::route::set_uri_frozen_for_test(&mut ps, true);
    // track_id(index) = index + 1, the session's subtitle identity space.
    crate::route::set_carried_subtitle_for_test(&mut ps, index + 1, index, codec);
    ps
}

fn recording_fetch(
    calls: Rc<RefCell<Vec<(String, String)>>>,
    body: Option<Vec<u8>>,
) -> impl Fn(&str, &str) -> Option<Vec<u8>> {
    move |key: &str, codec: &str| {
        calls.borrow_mut().push((key.to_string(), codec.to_string()));
        body.clone()
    }
}

/// A minimal valid `.pgs` stream: display sets at 1 s, 2 s and 3 s (90 kHz
/// ticks), each a PCS segment closed by END — the bytes the injected fetch
/// hands the preparer in place of Jellyfin's whole-film PGS track.
fn synthetic_pgs() -> Vec<u8> {
    fn seg(out: &mut Vec<u8>, pts_tick: u32, typ: u8, payload: &[u8]) {
        out.extend_from_slice(b"PG");
        out.extend_from_slice(&pts_tick.to_be_bytes());
        out.extend_from_slice(&pts_tick.to_be_bytes());
        out.push(typ);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
    }
    // Realistic payloads (mirroring make_fixtures' pgs_build): PCS carries
    // canvas/composition state/object count, WDS one window, PDS palette
    // entries, ODS a solid object. A cue is epoch-start (state 0x80, one
    // object); a CLEAR is normal state with zero objects.
    fn pcs(state: u8, num_objects: u8) -> Vec<u8> {
        let mut p = vec![0x07, 0x80, 0x04, 0x38, 0x10, 0, 0, state, 0, 0, num_objects];
        for i in 0..num_objects {
            p.extend_from_slice(&[0, i, 0, 0, 0x02, 0x58, 0x01, 0x68]);
        }
        p
    }
    fn cue_set(out: &mut Vec<u8>, pts_tick: u32) {
        seg(out, pts_tick, 0x16, &pcs(0x80, 1)); // PCS, epoch start, 1 object
        seg(out, pts_tick, 0x17, &[1, 0, 0x02, 0x58, 0x01, 0x68, 0, 100, 0, 50]); // WDS
        seg(out, pts_tick, 0x14, &[0, 0, 0, 16, 128, 128, 0, 1, 235, 128, 128, 255]); // PDS
        let mut ods_body = vec![0, 100, 0, 50];
        for _ in 0..50 {
            ods_body.extend_from_slice(&[0x00, 0xC0, 100, 0x01, 0x00, 0x00]);
        }
        let mut ods = vec![0, 0, 0, 0xC0];
        ods.extend_from_slice(&(ods_body.len() as u32).to_be_bytes()[1..]);
        ods.extend_from_slice(&ods_body);
        seg(out, pts_tick, 0x15, &ods); // ODS
        seg(out, pts_tick, 0x80, &[]); // END
    }
    fn clear_set(out: &mut Vec<u8>, pts_tick: u32) {
        seg(out, pts_tick, 0x16, &pcs(0x00, 0)); // PCS, normal state, 0 objects
        seg(out, pts_tick, 0x17, &[1, 0, 0x02, 0x58, 0x01, 0x68, 0, 100, 0, 50]); // WDS
        seg(out, pts_tick, 0x80, &[]); // END
    }
    let mut out = Vec::new();
    cue_set(&mut out, 1 * 90_000);
    clear_set(&mut out, 2 * 90_000);
    cue_set(&mut out, 3 * 90_000);
    out
}

/// The identity `prepare_uri_subtitles` builds for an `embedded_sub_session`
/// pick (server unset in these fixtures, item/source GUIDs as built there).
fn pgs_id(index: i64, sid: i64) -> super::uri::pgs::SourceIdentity {
    super::uri::pgs::SourceIdentity {
        server: crate::catalog::ServerId::UNSET,
        item: SUB_ITEM.into(),
        media_source: SUB_SOURCE.into(),
        stream_index: index,
        sid,
    }
}

/// The `Send` twin of [`recording_fetch`] for the seams that must outlive the
/// frame (a PGS hot-switch fetch runs on its worker thread).
fn recording_fetch_arc(
    calls: Arc<Mutex<Vec<(String, String)>>>,
    body: Option<Vec<u8>>,
) -> impl Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync + 'static {
    move |key: &str, codec: &str| {
        calls.lock().unwrap().push((key.to_string(), codec.to_string()));
        body.clone()
    }
}

/// Drop guard for PGS tests: the overlay source, the render ordinal and the
/// sidecar selection never leak into the next test, even on a panic halfway.
struct PgsGuard;
impl Drop for PgsGuard {
    fn drop(&mut self) {
        super::uri::pgs::stop();
        super::uri::text_fetch::cancel_pending();
        crate::player::request_subtitle(-1);
        super::sidecar::reset();
    }
}

/// Pump (briefly, on a 1 ms cadence) until the PGS worker's result installs.
/// The worker runs on its own thread; installation is the pump's job, so a
/// bounded number of frames is the honest wait.
fn pump_until_pgs_installed(
    ps: &mut crate::route::PlaybackSession,
    session: &mut TestSession,
    glue: &mut UriGlue,
    identity: &super::uri::pgs::SourceIdentity,
    from_now: u64,
) -> bool {
    for step in 0..300_u64 {
        pump(ps, session, glue, from_now + step);
        if super::uri::pgs::is_installed_for(identity) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    false
}

/// Pump (briefly, on a 1 ms cadence) until the embedded-text worker's result
/// installs — the text twin of [`pump_until_pgs_installed`].
fn pump_until_text_installed(
    ps: &mut crate::route::PlaybackSession,
    session: &mut TestSession,
    glue: &mut UriGlue,
    sid: i64,
    from_now: u64,
) -> bool {
    for step in 0..300_u64 {
        pump(ps, session, glue, from_now + step);
        if super::sidecar::selected_stream_id() == Some(sid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    false
}

/// The stated-empty `sourceInfo` (the measured PGS shape): seen, with no
/// subtitle track the pipeline exposes — the pump's fallback cue.
const SOURCE_INFO_EMPTY_SUBS: &str = r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"duration":90000,"numAudioTracks":1,"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"language":"en","pid":257}],"numSubtitleTracks":0,"subtitleTrackInfo":""}],"mediaId":"m1"}}"#;

/// The captured native-text `sourceInfo` (file `04a78e19…`): the same audio
/// list the mapping reads, plus four TEXT tracks the pipeline can draw.
const SOURCE_INFO_NATIVE_TEXTS: &str = r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"duration":90000,"numAudioTracks":2,"audioTrackInfo":[{"codec":"dts","channels":6,"language":"en","pid":257},{"codec":"ac3","channels":6,"language":"it","pid":258}],"numSubtitleTracks":4,"subtitleTrackInfo":[{"trackNum":0,"language":"en","type":"text","periodStart":0,"languageName":"English"},{"trackNum":1,"language":"en","type":"text","periodStart":0,"languageName":"English"},{"trackNum":2,"language":"it","type":"text","periodStart":0,"languageName":"Italian"},{"trackNum":3,"language":"it","type":"text","periodStart":0,"languageName":"Italian"}]}],"mediaId":"m1"}}"#;

/// Land a `sourceInfo` message on the session (through its own poll, so the
/// seen flag and the track lists are the session's when the glue next runs,
/// exactly as on a pump frame).
fn queue_source_info(session: &mut TestSession, payload: &str, now: u64) {
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(sub, "subscribe", payload);
    let _ = session.poll(now, &mt());
}

fn queue_empty_source_info(session: &mut TestSession, now: u64) {
    queue_source_info(session, SOURCE_INFO_EMPTY_SUBS, now);
}

/// Settle an embedded TEXT pick whose track the pipeline does not expose:
/// land the stated-empty `sourceInfo`, then run the pump's own hot-switch
/// decision over the injected fetch (the fallback worker starts there).
fn start_text_fallback_via_pump<F: Fn(&str, &str) -> Option<Vec<u8>> + Send + 'static>(
    ps: &crate::route::PlaybackSession,
    session: &mut TestSession,
    glue: &mut UriGlue,
    now: u64,
    fetch: F,
) {
    queue_empty_source_info(session, now);
    super::uri_route::check_embedded_hot_switch_seamed(ps, session, glue, now + 1, fetch, || true);
}

/// How many sent calls named `method` (and optionally containing `needle`).
fn sent_count(session: &mut TestSession, method: &str, needle: &str) -> usize {
    session
        .client_mut()
        .transport()
        .sent
        .iter()
        .filter(|(_, m, p)| m == method && p.contains(needle))
        .count()
}

fn installed_sidecar_script() -> String {
    let source = super::sidecar::ass_source(false).expect("subtitle installed with the renderer");
    match &source.content {
        super::ass::Content::Script { bytes, .. } => String::from_utf8(bytes.to_vec()).unwrap(),
        _ => panic!("the installed whole-file source is a script"),
    }
}

/// The owner's case: a DTS:X file whose selected subtitle is embedded. The plan is
/// built from the session's carried facts, the planned server key is fetched before
/// the play, and the cues are installed with the app renderer — no decline.
#[test]
fn embedded_text_subtitle_plays_on_uri() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();

    // SRT source: asked of the server as Stream.srt, converted by the text path.
    let ps = embedded_sub_session(4, "srt");
    let calls = Rc::new(RefCell::new(Vec::new()));
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nHello URI\n\n2\n00:00:05,000 --> 00:00:07,000\nSecond cue\n";
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(prepared, Ok(()), "the embedded text track is obtainable before play");
    assert_eq!(
        calls.borrow().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt"), "srt".to_string())],
        "the fetch rides the plan's server key for the embedded index"
    );
    assert!(super::sidecar::selected());
    let script = installed_sidecar_script();
    assert!(script.contains("Hello URI"), "cue delivered to the renderer: {script}");
    assert!(script.contains("Second cue"), "every cue, not just the first: {script}");
    assert!(
        super::uri_route::SubtitleDecline::FetchFailed.log_line().contains("subtitle-unobtainable"),
        "premise: the decline vocabulary is the closed runtime token"
    );

    // ASS source: asked as Stream.ass and RETAINED authored (libass styling intact),
    // not flattened to plain text.
    super::sidecar::reset();
    let ps = embedded_sub_session(2, "ass");
    let calls = Rc::new(RefCell::new(Vec::new()));
    let ass = b"[Script Info]\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\pos(300,100)}Signed\n";
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(ass.to_vec())),
    );
    assert_eq!(prepared, Ok(()));
    assert_eq!(
        calls.borrow().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/2/0/Stream.ass"), "ass".to_string())]
    );
    let script = installed_sidecar_script();
    assert!(script.contains("{\\pos(300,100)}Signed"), "authored ASS kept whole: {script}");
    super::sidecar::reset();
}

/// The measured defect: on Jellyfin `cur_rk` is the DECIMAL ratingKey minted
/// from the item GUID (`jf::ids::rating_key`), not the GUID — an endpoint built
/// from it (`/Videos/{decimal}/…`) answers 404. With the decimal key installed
/// and the GUID in the play URL, the GUID wins and the fetch succeeds; the
/// fetch key also carries the URL's `MediaSourceId` as its source segment.
#[test]
fn embedded_sub_fetch_uses_url_guid_not_decimal_rating_key() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let rk = crate::jf::ids::rating_key(SUB_ITEM);
    assert!(
        !rk.is_empty() && rk != SUB_ITEM && rk.bytes().all(|b| b.is_ascii_digit()),
        "premise: the ratingKey is a decimal key, not the GUID: {rk}"
    );
    let mut ps = embedded_sub_session(4, "srt");
    crate::route::set_cur_rk_for_test(&mut ps, &rk);
    assert_eq!(crate::route::cur_rk(&ps), rk, "premise: the decimal key is installed");
    let calls = Rc::new(RefCell::new(Vec::new()));
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nHello URI\n";
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(prepared, Ok(()), "the GUID endpoint serves the embedded track");
    assert_eq!(
        calls.borrow().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt"), "srt".to_string())],
        "the fetch key names the URL GUID and the URL media source, never the decimal ratingKey"
    );
    super::sidecar::reset();
}

/// A decimal key in either place resolves back to the GUID through
/// `jf::ids::guid_of_key` (the map of the keys this process minted): a URL
/// naming the decimal segment, and a URL naming no item at all with the
/// decimal key on the session. Both fetch the GUID endpoint.
#[test]
fn embedded_sub_fetch_resolves_decimal_keys_to_the_guid() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let rk = crate::jf::ids::rating_key(SUB_ITEM);
    assert!(!rk.is_empty(), "premise: the GUID minted a decimal key");
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nHello URI\n";
    let expected =
        format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt");

    // The URL carries the decimal segment.
    let mut ps = embedded_sub_session(4, "srt");
    crate::route::set_url(
        &mut ps,
        &format!(
            "http://tv.local:8096/Videos/{rk}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"
        ),
    );
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(prepared, Ok(()), "a decimal URL segment resolves to the GUID");
    assert_eq!(
        calls.borrow().as_slice(),
        &[(expected.clone(), "srt".to_string())],
        "the fetch key names the GUID the decimal key resolves to"
    );
    super::sidecar::reset();

    // The URL names no item segment; the session's decimal key resolves.
    let mut ps = embedded_sub_session(4, "srt");
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_cur_rk_for_test(&mut ps, &rk);
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(prepared, Ok(()), "a decimal cur_rk resolves when the URL names no item");
    assert_eq!(
        calls.borrow().as_slice(),
        &[(expected, "srt".to_string())],
        "the fetch key names the GUID the decimal key resolves to"
    );
    super::sidecar::reset();
}

/// `media_source_id` comes from the play URL's `MediaSourceId` query: present
/// (every Jellyfin direct-play URL `jf::convert::part_key` builds) the planned
/// endpoint carries it as its source segment; absent, `cues::plan` declines
/// `ExternalUnavailable` before any fetch — an empty source segment would be
/// another 404 path.
#[test]
fn embedded_sub_without_media_source_id_declines_without_fetch() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nHello URI\n";

    // Present: the URL's MediaSourceId reaches the endpoint.
    let ps = embedded_sub_session(4, "srt");
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(prepared, Ok(()));
    assert!(
        calls.borrow()[0].0.contains(&format!("/{SUB_SOURCE}/")),
        "the URL's MediaSourceId is the endpoint's source segment: {:?}",
        calls.borrow()
    );
    super::sidecar::reset();

    // Absent: no source can be named, so no fetch is attempted.
    let mut ps = embedded_sub_session(4, "srt");
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true"),
    );
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(
        prepared,
        Err(super::uri_route::SubtitleDecline::Unobtainable),
        "without a MediaSourceId the plan declines before the fetch"
    );
    assert!(calls.borrow().is_empty(), "no fetch without a media source");
    assert!(!super::sidecar::selected(), "nothing installed beside the feed's own track");
    super::sidecar::reset();
}

/// The negotiated delivery verdict propagates instead of a forced optimistic
/// `true`: a burned delivery is `ServerRefused` at the plan (declining
/// `Unobtainable` here) with no fetch at all — the `cues::plan` behaviour for
/// `supports_external_stream: false` with no delivery URL — and an external
/// delivery is fetched from the server's own path, query dropped, which needs
/// no `MediaSourceId` in the play URL because the server already named the
/// file.
#[test]
fn burned_and_external_subtitle_deliveries_propagate_to_the_plan() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();

    // Burned: refused at the plan, never fetched.
    let mut ps = embedded_sub_session(4, "srt");
    crate::route::set_subtitle_delivery_for_test(
        &mut ps,
        Some(crate::catalog::SubtitleDelivery::Burned),
    );
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(b"never fetched".to_vec())),
    );
    assert_eq!(
        prepared,
        Err(super::uri_route::SubtitleDecline::Unobtainable),
        "a burned delivery declines at the choice point (ServerRefused in the plan)"
    );
    assert!(calls.borrow().is_empty(), "a burned delivery is refused at the plan, not fetched");
    assert!(!super::sidecar::selected(), "nothing installed beside the feed's own track");

    // External: the server's own path is fetched, credential query dropped,
    // and no MediaSourceId in the play URL is needed.
    let mut ps = embedded_sub_session(4, "srt");
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true"),
    );
    crate::route::set_subtitle_delivery_for_test(
        &mut ps,
        Some(crate::catalog::SubtitleDelivery::External {
            path: format!(
                "/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt?api_key=tok"
            ),
            codec: "srt".to_string(),
        }),
    );
    let calls = Rc::new(RefCell::new(Vec::new()));
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nExternal cue\n";
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(prepared, Ok(()), "an external delivery is fetchable as the server named it");
    assert_eq!(
        calls.borrow().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt"), "srt".to_string())],
        "the server's own delivery path is fetched, its credential query dropped"
    );
    super::sidecar::reset();
}

/// The third delivery verdict: `Embedded` plans as `Embed` with NO delivery
/// URL — the plan builds the endpoint from the item/media-source ids, exactly
/// the fetch the optimistic `None` case makes, and installs the cues.
#[test]
fn embedded_subtitle_delivery_plans_the_embed_endpoint() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let mut ps = embedded_sub_session(4, "srt");
    crate::route::set_subtitle_delivery_for_test(
        &mut ps,
        Some(crate::catalog::SubtitleDelivery::Embedded),
    );
    let calls = Rc::new(RefCell::new(Vec::new()));
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nEmbedded delivery cue\n";
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(prepared, Ok(()), "an Embed delivery is fetchable at the built endpoint");
    assert_eq!(
        calls.borrow().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt"), "srt".to_string())],
        "no delivery URL rides an Embed plan: the endpoint is built from the ids"
    );
    assert!(installed_sidecar_script().contains("Embedded delivery cue"));
    super::sidecar::reset();
}

/// `subtitle_item_id` edge spellings: a dashed upper-case GUID in the play
/// URL resolves to its normalized form; a decimal ratingKey nobody minted in
/// this process (and an empty one) resolves to nothing and the prepare
/// declines `Unobtainable` before any fetch — never a `/Videos/{decimal}/…`
/// guess.
#[test]
fn subtitle_item_id_dashed_upper_guid_and_unminted_decimal_decline() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nHello URI\n";

    // Dashed, upper-case GUID segment in the URL.
    let mut ps = embedded_sub_session(4, "srt");
    crate::route::set_url(
        &mut ps,
        &format!(
            "http://tv.local:8096/Videos/01234567-89AB-CDEF-0123-456789ABCDEF/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}&PlaySessionId=ps-1&ApiKey=tok"
        ),
    );
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), Some(srt.to_vec())),
    );
    assert_eq!(prepared, Ok(()), "a dashed upper-case GUID names the item");
    assert_eq!(
        calls.borrow().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt"), "srt".to_string())],
        "the endpoint segment is the normalized (undashed, lower-case) GUID"
    );
    super::sidecar::reset();

    // No item segment in the URL and a decimal key this process never minted:
    // nothing resolves, so the plan declines before any fetch.
    for rk in ["9876543210987654", ""] {
        let mut ps = embedded_sub_session(4, "srt");
        crate::route::set_url(
            &mut ps,
            &format!(
                "http://tv.local:8096/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}&PlaySessionId=ps-1&ApiKey=tok"
            ),
        );
        crate::route::set_cur_rk_for_test(&mut ps, rk);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let prepared = super::uri_route::prepare_uri_subtitles_with(
            &ps,
            recording_fetch(calls.clone(), Some(srt.to_vec())),
        );
        assert_eq!(
            prepared,
            Err(super::uri_route::SubtitleDecline::Unobtainable),
            "rk={rk:?} names no GUID: decline before the fetch"
        );
        assert!(calls.borrow().is_empty(), "no fetch without an item GUID (rk={rk:?})");
        assert!(!super::sidecar::selected(), "nothing installed (rk={rk:?})");
        super::sidecar::reset();
    }
}

/// PGS is carried by this lane now: the plan's raw `Stream.pgs` key is fetched
/// (never rewritten to `.srt`), parsed and installed as the overlay source —
/// no decline, no handoff, nothing installed with the text renderer. A failed
/// fetch declines exactly like a text track, installing nothing.
#[test]
fn pgs_bitmap_subtitle_is_carried_by_the_uri_lane() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    super::uri::pgs::stop();
    // embedded_sub_session(5, "pgs"): sid 6, stream index 5.
    let ps = embedded_sub_session(5, "pgs");

    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), None),
    );
    assert_eq!(
        prepared,
        Err(super::uri_route::SubtitleDecline::FetchFailed),
        "a PGS fetch that fails declines, like every other track"
    );
    assert_eq!(
        calls.borrow().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/5/0/Stream.pgs"), "pgs".to_string())],
        "the planned .pgs key is asked verbatim, never rewritten to .srt"
    );
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "nothing installed on failure");

    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_seamed(
        &ps,
        recording_fetch(calls.clone(), Some(synthetic_pgs())),
        || true,
    );
    assert_eq!(prepared, Ok(()), "a fetched PGS track is carried on the TV-player lane");
    assert_eq!(
        calls.borrow().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/5/0/Stream.pgs"), "pgs".to_string())]
    );
    assert!(super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "the overlay source is installed for the pick");
    assert!(!super::sidecar::selected(), "no text renderer selection shadows the bitmap source");

    // The pump's step hands every due set to the decoder hook exactly once.
    // On the host the hook is ABI-gated off (no libavcodec bound), so the
    // count and the cursor are the lane's half of the contract here; the
    // C decode + rendering are exercised only on device.
    crate::player::request_subtitle(0);
    assert_eq!(super::uri::pgs::advance(0), 3, "the 1s/2s/3s sets are due at playhead 0");
    assert_eq!(super::uri::pgs::advance(0), 0, "and are not handed over twice");
    crate::player::request_subtitle(-1);
    assert_eq!(super::uri::pgs::advance(0), 0, "Off decodes nothing");

    assert!(super::uri::pgs::stop());
    super::sidecar::reset();
}

/// The bitmap formats this lane still cannot draw (VobSub/DVB) keep declining
/// with the dedicated reason, without fetching — the feed's demuxer-decoded
/// bitmap path draws them instead.
#[test]
fn vobsub_and_dvb_bitmap_subtitles_still_decline() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    super::uri::pgs::stop();
    for (index, codec) in [(5_i64, "dvdsub"), (6, "dvbsub")] {
        let ps = embedded_sub_session(index, codec);
        let calls = Rc::new(RefCell::new(Vec::new()));
        let prepared = super::uri_route::prepare_uri_subtitles_with(
            &ps,
            recording_fetch(calls.clone(), Some(synthetic_pgs())),
        );
        assert_eq!(
            prepared,
            Err(super::uri_route::SubtitleDecline::BitmapUnsupported),
            "{codec} still declines"
        );
        assert!(calls.borrow().is_empty(), "a {codec} track is never fetched for a play that declines");
        assert!(
            !super::uri::pgs::is_installed_for(&pgs_id(index, index + 1)),
            "no overlay source installed for {codec}"
        );
    }
    assert!(!super::sidecar::selected(), "nothing installed beside the feed's own track");
    assert!(
        super::uri_route::SubtitleDecline::BitmapUnsupported
            .log_line()
            .contains("subtitle-unobtainable"),
        "the dedicated decline still rides the closed runtime vocabulary"
    );
    super::sidecar::reset();
}

/// A sidecar whose fetch has not failed keeps its existing behaviour exactly:
/// the preparer touches nothing (the sidecar's own async fetch and renderer
/// are the feed path's, unchanged). A failed fetch is the one exception — it
/// declines/hands off instead of vanishing (see
/// `sidecar_fetch_failure_hands_off_to_the_feed`).
#[test]
fn sidecar_unchanged() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let mut ps = embedded_sub_session(4, "srt");
    // Commit an external pick: stream id set, sidecar flag set, embedded facts dropped.
    crate::route::commit_subtitle_selection(&mut ps, -1, 9, false);
    assert!(crate::route::subtitle_is_sidecar(&ps), "premise: the pick is a sidecar");
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), None),
    );
    assert_eq!(prepared, Ok(()), "a sidecar with no failed fetch never declines this lane");
    assert!(calls.borrow().is_empty(), "and never fetches on the embedded path");
    super::sidecar::reset();
}

/// Subs Off: the preparer is a no-op and the play is exactly what it was.
#[test]
fn no_subtitle_unchanged() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let ps = crate::route::PlaybackSession::default();
    assert_eq!(crate::route::cur_sub_sid(&ps), 0, "premise: no subtitle selected");
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), None),
    );
    assert_eq!(prepared, Ok(()));
    assert!(calls.borrow().is_empty());
}

/// A fetch that fails BEFORE the play declines the play at the choice point (the
/// engine falls through to the feed arm on this error): nothing is installed, so
/// the feed draws its own track and no post-play fetch exists to fail silently.
#[test]
fn fetch_failure_hands_off_before_play() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let ps = embedded_sub_session(4, "srt");
    let calls = Rc::new(RefCell::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(calls.clone(), None),
    );
    assert_eq!(prepared, Err(super::uri_route::SubtitleDecline::FetchFailed));
    assert_eq!(calls.borrow().len(), 1, "the planned key was attempted exactly once");
    assert!(super::sidecar::ass_source(false).is_none(), "no partial install survives the decline");
    assert!(!super::sidecar::selected(), "no selection shadows the feed's embedded track");

    // An undecodable body (a server error page in subtitle clothing) declines the
    // same way: known before play, never a silent subtitle-less URI play.
    let prepared = super::uri_route::prepare_uri_subtitles_with(
        &ps,
        recording_fetch(
            Rc::new(RefCell::new(Vec::new())),
            Some(b"<html><body>not a subtitle</body></html>".to_vec()),
        ),
    );
    assert_eq!(prepared, Err(super::uri_route::SubtitleDecline::FetchFailed));
    assert!(super::sidecar::ass_source(false).is_none());
    super::sidecar::reset();
}

#[test]
fn seek_refusal_abandons_the_spinner() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    session.client_mut().transport().fail_seek = true;
    crate::player::request_seek(30_000_000_000);
    assert!(SHARED.seeking.load(Relaxed), "premise: the seek is armed");
    pump(&mut ps, &mut session, &mut glue, 100);
    assert!(!SHARED.seeking.load(Relaxed), "the refusal disarmed the spinner");
    assert_eq!(SHARED.seek_display_ns.load(Relaxed), -1, "no stale seek target");
    assert_eq!(TX.seek_to_ns.load(Relaxed), -1, "the mailbox was consumed, not left armed");
}

/// One handoff, at confirmed − 1.5 s: a seek that never lands times out in the
/// session and the pump surfaces exactly that position (not the seek target).
#[test]
fn handoff_resumes_from_confirmed_minus_backoff() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::player::request_seek(60_000_000_000);
    let outcome = pump(&mut ps, &mut session, &mut glue, 100);
    assert!(matches!(outcome, UriPumpOutcome::Live), "seek sent, in flight");
    let outcome = pump(&mut ps, &mut session, &mut glue, 100 + SEEK_TIMEOUT_MS + 1);
    match outcome {
        UriPumpOutcome::HandedOff { position_ms, .. } => {
            assert_eq!(
                position_ms,
                Some(5_000 - super::uri::session::PREPARE_FEED_BACKOFF_MS),
                "confirmed 5000 minus the 1.5s backoff, not the 60s target"
            );
        }
        _ => panic!("expected the one handoff"),
    }
    // And no second handoff: the terminal state persists in the session, so the
    // latch turns later frames into a plain Ended — never another HandedOff.
    let again = pump(&mut ps, &mut session, &mut glue, 100 + SEEK_TIMEOUT_MS + 2);
    assert!(matches!(again, UriPumpOutcome::Ended), "the handoff fired exactly once");
}

/// A pre-play refusal (here the load never completes, before any sample) hands
/// off at the armed resume position — not 0:00, which would lose the resume and
/// let the feed's first `/Progress` rewrite the server's resume point to ~0. A
/// play with no resume armed hands off at 0 (`None` → `run_handoff`'s 0).
#[test]
fn pre_play_refusal_hands_off_at_the_resume_position() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun_with_resume(90_000_000_000, Some(42_000), None);
    let mut glue = UriGlue::default();
    let outcome = pump(&mut ps, &mut session, &mut glue, 10);
    assert!(matches!(outcome, UriPumpOutcome::Live), "load sent, still starting");
    assert_eq!(session.clock().confirmed_ms(), None, "pre-play: no sample exists yet");
    let outcome = pump(&mut ps, &mut session, &mut glue, 10 + LOAD_TIMEOUT_MS + 1);
    match outcome {
        UriPumpOutcome::HandedOff { position_ms, .. } => {
            assert_eq!(position_ms, Some(42_000), "the armed resume, not 0");
        }
        _ => panic!("expected the one handoff"),
    }

    let mut bare = begun_with_resume(90_000_000_000, None, None);
    let mut glue = UriGlue::default();
    let outcome = pump(&mut ps, &mut bare, &mut glue, 10);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    let outcome = pump(&mut ps, &mut bare, &mut glue, 10 + LOAD_TIMEOUT_MS + 1);
    match outcome {
        UriPumpOutcome::HandedOff { position_ms, .. } => {
            assert_eq!(position_ms, None, "no resume armed: the feed starts at 0");
        }
        _ => panic!("expected the one handoff"),
    }
}

#[test]
fn audio_switch_waits_for_audioinfo_agreement() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":1,"codec":"DTS","channels":6,"language":"en","pid":257},{"index":0,"codec":"AAC","channels":2,"language":"en","pid":258}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2},{"index":1,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert_eq!(session.source_tracks().len(), 2, "premise: sourceInfo landed");
    assert_eq!(session.tracks().len(), 2, "premise: audioInfo landed");
    assert!(!session.tracks_follow_source(), "premise: explicit list, forced map");
    // Scripted-service consistency: sourceInfo lists tracks in FILE order
    // (DTS, AAC) with each entry's "index" naming its SERVICE index (AAC=0,
    // DTS=1), exactly as the merged core verifies them (got_descriptor_of);
    // audioInfo lists them in service order. (An earlier script keyed
    // sourceInfo by list position, contradicting audioInfo — the core's
    // mismatch guard rightly refused that landing.)
    // The merged core records the SERVICE-selected track (audioInfo.track = 0)
    // as selected_audio when no desired track was given at begin: Some(0) here
    // is that current track, not a landed switch. The switch below must be the
    // only thing that moves it to 1, and only on agreement.
    assert_eq!(session.selected_audio(), Some(0), "premise: service-selected track recorded");
    // Container ordinal 0 is the DTS track (source order); the service lists it
    // second (index 1). The mapper must find 1, and the recorded selection must
    // not move until the service agrees.
    let before = session.client_mut().transport().sent.len();
    switch_audio_uri(&ps, &mut session, 0, 100).expect("map is forced");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")), "{sent:?}");
    assert_eq!(session.selected_audio(), Some(0), "sent is not landed: still the previously selected track");
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 101);
    assert_eq!(session.selected_audio(), Some(0), "the ack alone does not land it either");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 102);
    assert_eq!(session.selected_audio(), Some(1), "audioInfo agreement lands it");

    // Duplicates cannot be verified: Ambiguous, nothing sent.
    let (mut ps2, mut dup, mut glue2) = playing_session(90_000_000_000);
    queue_tracks(
        &mut dup,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"language":"en"},{"index":1,"codec":"AAC","channels":2,"language":"en"}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2},{"index":1,"codec":"AAC","channels":2}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps2, &mut dup, &mut glue2, 30);
    let before = dup.client_mut().transport().sent.len();
    assert_eq!(switch_audio_uri(&ps2, &mut dup, 1, 100), Err(TrackMapError::Ambiguous));
    assert!(
        !dup.client_mut().transport().sent[before..].iter().any(|(_, m, _)| m == "selectTrack"),
        "an ambiguous switch sends nothing and reloads nothing"
    );
}

/// The captured on-device shape: `sourceInfo` lists its audio tracks under
/// `programInfo[].audioTrackInfo`, not under a direct `audioTrackInfo` key, and
/// carries the media id itself. The session's source list must land from the
/// programme list exactly as from the direct shape — while it stayed empty,
/// `settle_startup_audio` returned early and `switch_audio_uri` refused with
/// `TrackMapError::NoMatch`. Same scripted-service consistency as
/// `audio_switch_waits_for_audioinfo_agreement`: the programme lists tracks in
/// file order (DTS, AAC) with each entry's `index` naming its service index,
/// and `audioInfo` lists them in service order.
#[test]
fn programme_source_info_tracks_feed_the_map_not_no_match() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"duration":90000,"audioTrackInfo":[{"index":1,"codec":"DTS","channels":6,"language":"en","pid":257},{"index":0,"codec":"AAC","channels":2,"language":"en","pid":258}]}],"mediaId":"m1"}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2},{"index":1,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert_eq!(
        session.source_tracks().len(),
        2,
        "premise: programme sourceInfo landed, not an empty list"
    );
    assert_eq!(session.source_tracks()[0].pid, Some(257));
    assert_eq!(session.tracks().len(), 2, "premise: audioInfo landed");
    // Container ordinal 0 is DTS, which the service lists second: the mapper
    // must find service index 1 and send its selectTrack — with an empty
    // source list this switch was refused as NoMatch before sending anything.
    let before = session.client_mut().transport().sent.len();
    switch_audio_uri(&ps, &mut session, 0, 100).expect("programme tracks reach the mapper");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "{sent:?}"
    );
}

/// A mapping refusal speaks in the closed T6 vocabulary on the event log —
/// `map declined reason=…` is how a track-pick decline is diagnosable without
/// reading the code (it was previously never emitted at all).
#[test]
fn a_map_refusal_emits_t6() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut dup, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut dup,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"language":"en"},{"index":1,"codec":"AAC","channels":2,"language":"en"}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2},{"index":1,"codec":"AAC","channels":2}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut dup, &mut glue, 30);
    let attempt = dup.attempt();
    let before = eventlog_len();
    assert_eq!(switch_audio_uri(&ps, &mut dup, 1, 100), Err(TrackMapError::Ambiguous));
    let tail = eventlog_tail_from(before);
    assert!(
        tail.contains(&format!("uri#{attempt}: map declined tracks=2 reason=ambiguous")),
        "the T6 line missing from the log tail: {tail:?}"
    );
}

/// Defect E: a startup track-map decline used to ride the handoff as the
/// coarse string "track-map", which `handoff_reason` did not know — so the
/// Info line fell back to `service-error` ("the TV reported an error") while
/// T6 on the log knew the real cause. The precise `RuntimeReason` now rides
/// the glue/handoff, and the Info line names it.
#[test]
fn a_track_map_decline_names_its_real_reason_on_the_info_line() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"language":"en"},{"index":1,"codec":"AAC","channels":2,"language":"en"}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2},{"index":1,"codec":"AAC","channels":2}],"mediaId":"m1"}}"#,
    );
    // A viewer pick staged before the startup choice settles: the settlement
    // maps it, declines (duplicate descriptors), and stops into the handoff.
    SHARED.desired_audio_idx.store(1, Relaxed);
    let outcome = pump(&mut ps, &mut session, &mut glue, 30);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the decline stops the play this frame");
    let outcome = pump(&mut ps, &mut session, &mut glue, 31);
    match outcome {
        UriPumpOutcome::HandedOff { position_ms, reason } => {
            assert_eq!(
                reason,
                RuntimeReason::MapAmbiguous,
                "the precise T6 reason rides the handoff, not a coarse track-map token"
            );
            assert_eq!(reason.wire(), "map-ambiguous");
            assert_eq!(
                position_ms,
                Some(5_000 - super::uri::session::PREPARE_FEED_BACKOFF_MS),
                "handed off at the confirmed position, not at 0"
            );
            // The Info line for that reason: its own sentence, never the
            // generic service-error one.
            let line = super::engine_badge::line_for_wire(reason.wire());
            assert_eq!(
                line,
                super::engine_badge::runtime_reason_phrase(RuntimeReason::MapAmbiguous)
            );
            assert_ne!(
                line,
                super::engine_badge::line_for_wire(RuntimeReason::ServiceError.wire()),
                "a track-map decline must not read as the TV reported an error"
            );
            // The string-shaped path agrees: the wire token maps back.
            assert_eq!(
                nj_platform::tv::uri::diag::handoff_reason(reason.wire()),
                RuntimeReason::MapAmbiguous
            );
        }
        _ => panic!("expected the handoff to the feed"),
    }
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// The captured on-device shape that used to decline every multi-audio file:
/// `audioInfo` names only the current track (`{"track":0,"mediaId":"m1"}`, no
/// codec or channels) while `sourceInfo.programInfo[].audioTrackInfo` lists
/// all three. The session expands the single report onto the programme rows,
/// so the carried pick (ordinal 0, the service's own current track) settles
/// in place — no `selectTrack`, no stop, no handoff.
#[test]
fn single_audio_info_and_programme_source_tracks_settle_without_handoff() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}],"mediaId":"m1"}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    SHARED.desired_audio_idx.store(0, Relaxed);
    let outcome = pump(&mut ps, &mut session, &mut glue, 30);
    assert!(matches!(outcome, UriPumpOutcome::Live), "settled in place, no handoff");
    assert_eq!(session.tracks().len(), 3, "premise: the single report expanded");
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert!(session.tracks()[0].selected, "track 0 is the reported current track");
    assert_eq!(session.selected_audio(), Some(0));
    assert!(
        !session
            .client_mut()
            .transport()
            .sent
            .iter()
            .any(|(_, m, _)| m == "selectTrack" || m == "unload"),
        "already selected: no selectTrack and no stop"
    );
    // A direct switch to the same ordinal is likewise Ok, sending nothing.
    let before = session.client_mut().transport().sent.len();
    switch_audio_uri(&ps, &mut session, 0, 100).expect("already-selected ordinal settles");
    assert!(
        !session.client_mut().transport().sent[before..]
            .iter()
            .any(|(_, m, _)| m == "selectTrack"),
        "nothing sent for the already-selected ordinal"
    );
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// Switching away from the current track on a fused list: the `sourceInfo`
/// rows carry fallback indices `0..n` (no `index` field on the device), so
/// the identity map sends ordinal 1 as service index 1 — the Plyn
/// index == ordinal hypothesis — and the switch lands only on the service's
/// `trackSelected` agreement. Here the source list arrives a poll *after*
/// the single-track `audioInfo` and the expansion still applies.
#[test]
fn fused_switch_to_another_ordinal_selects_its_index_and_verifies() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert_eq!(session.tracks().len(), 3, "premise: late sourceInfo expanded the single report");
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert!(session.tracks()[0].selected);
    let before = session.client_mut().transport().sent.len();
    switch_audio_uri(&ps, &mut session, 1, 100).expect("identity map over the fused lists");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "ordinal 1 selects service index 1: {sent:?}"
    );
    assert_eq!(session.selected_audio(), Some(0), "sent is not landed");
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 101);
    assert_eq!(session.selected_audio(), Some(0), "the ack alone does not land it");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 102);
    assert_eq!(session.selected_audio(), Some(1), "trackSelected confirms the fused-index switch");
}

/// The on-device mid-play refusal: a 3-track file whose `sourceInfo` rows
/// repeat one PID. The two lists are identical (the service list is rebuilt
/// from the source rows), so the old forced map declined `NoMatch` on the
/// duplicate PID and no `selectTrack` was ever sent. Over the fused list the
/// switch is identity: ordinal 1 sends `selectTrack` index 1 and lands only
/// on the service's `trackSelected`. A later single-track `audioInfo` keeps
/// the 3-row list with the selection moved, and an out-of-range ordinal
/// declines `NoMatch` exactly once.
#[test]
fn fused_duplicate_pid_switch_sends_by_ordinal_and_confirms() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":257},{"codec":"AAC","channels":2,"language":"en","pid":257}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert_eq!(session.tracks().len(), 3, "premise: three source rows");
    assert_eq!(session.selected_audio(), Some(0), "premise: track 0 playing");
    let attempt = session.attempt();
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    switch_audio_uri(&ps, &mut session, 1, 100).expect("identity map over the fused lists");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "ordinal 1 selects service index 1 despite the duplicate PIDs: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains(&format!("uri#{attempt}: select sent kind=audio index=1")),
        "T7 sent by ordinal: {tail:?}"
    );
    assert!(!tail.contains("map declined"), "no map decline over the fused list: {tail:?}");
    assert_eq!(session.selected_audio(), Some(0), "sent is not landed");
    let select = session.client_mut().transport().request_of("selectTrack");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 101);
    assert_eq!(session.selected_audio(), Some(0), "the ack alone does not land it");
    let before_log = eventlog_len();
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 102);
    assert_eq!(session.selected_audio(), Some(1), "trackSelected confirms the switch");
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("audio confirmed index=1 want=ac3/5.1 got=ac3/5.1 via=trackselected"),
        "T8 confirmed on the fused descriptor: {tail:?}"
    );
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff stop for a fused switch"
    );
    // A later single-track audioInfo naming the new current track keeps the
    // fused list whole and moves only the selected flag.
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"audioInfo":{"track":1,"mediaId":"m1"}}"#);
    pump(&mut ps, &mut session, &mut glue, 103);
    assert!(session.tracks_follow_source(), "still fused after the update");
    assert_eq!(session.tracks().len(), 3, "the update did not shrink tracks");
    assert!(!session.tracks()[0].selected && session.tracks()[1].selected);
    assert_eq!(session.selected_audio(), Some(1));
    // Out of range declines once, in the closed vocabulary, sending nothing.
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 5, 104),
        Err(TrackMapError::NoMatch),
        "ordinal 5 is outside the fused list"
    );
    let tail = eventlog_tail_from(before_log);
    let needle = format!("uri#{attempt}: map declined tracks=3 reason=no-match");
    assert_eq!(
        tail.matches(needle.as_str()).count(),
        1,
        "exactly one T6 decline: {tail:?}"
    );
    assert!(
        !session.client_mut().transport().sent[before..]
            .iter()
            .any(|(_, m, _)| m == "selectTrack"),
        "an out-of-range switch sends nothing"
    );
    assert_eq!(session.selected_audio(), Some(1), "the decline changed nothing");
}

/// Duplicate descriptors on the fused list (two identical AAC rows, no PIDs
/// stated) declined `Ambiguous` under the forced map. Identity sends
/// ordinal 1 — a descriptor distinct from the playing DTS row — as
/// `selectTrack` index 1, with no map decline.
#[test]
fn fused_duplicate_descriptors_switch_sends_by_ordinal() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en"},{"codec":"AAC","channels":2,"language":"en"},{"codec":"AAC","channels":2,"language":"en"}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert_eq!(session.tracks().len(), 3, "premise: three source rows");
    let attempt = session.attempt();
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    switch_audio_uri(&ps, &mut session, 1, 100).expect("identity map over the fused lists");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "ordinal 1 selects service index 1 despite the duplicate descriptors: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains(&format!("uri#{attempt}: select sent kind=audio index=1")),
        "T7 sent by ordinal: {tail:?}"
    );
    assert!(!tail.contains("map declined"), "no map decline over the fused list: {tail:?}");
}

/// The bypass is only for fused lists: an explicit multi-track `audioInfo`
/// keeps the forced map, and duplicate PIDs there still decline `NoMatch`
/// with nothing sent.
#[test]
fn explicit_list_duplicate_pid_still_declines_no_match() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"language":"en","pid":256},{"index":1,"codec":"DTS","channels":6,"language":"en","pid":256}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2,"pid":256},{"index":1,"codec":"DTS","channels":6,"pid":256}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(!session.tracks_follow_source(), "premise: explicit list, not fused");
    assert_eq!(session.tracks().len(), 2, "premise: the explicit list stands");
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 1, 100),
        Err(TrackMapError::NoMatch),
        "duplicate PIDs on an explicit list still decline"
    );
    assert!(
        !session.client_mut().transport().sent[before..]
            .iter()
            .any(|(_, m, _)| m == "selectTrack"),
        "a declined explicit switch sends nothing"
    );
}

/// The device's `pid:-1`-on-every-track shape on an EXPLICIT list: with the
/// PID sanitized to "none stated", the forced map decides by descriptors and
/// a distinct-descriptor pick maps and sends — where three literal `-1`
/// PIDs used to decline `NoMatch` before descriptors were ever consulted.
#[test]
fn explicit_list_with_device_minus_one_pids_maps_by_descriptor() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"dts","channels":8,"language":"en","pid":-1},{"index":1,"codec":"ac3","channels":6,"language":"en","pid":-1},{"index":2,"codec":"aac","channels":2,"language":"en","pid":-1}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"dts","channels":8,"pid":-1},{"index":1,"codec":"ac3","channels":6,"pid":-1},{"index":2,"codec":"aac","channels":2,"pid":-1}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(!session.tracks_follow_source(), "premise: explicit list, not fused");
    assert!(
        session.source_tracks().iter().all(|t| t.pid.is_none()),
        "premise: pid:-1 read as none stated: {:?}",
        session.source_tracks()
    );
    assert_eq!(session.tracks().len(), 3, "premise: the explicit list stands");
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 2, 100),
        Ok(super::uri_route::AudioSwitchOutcome::Sent),
        "distinct descriptors map without any PID identity"
    );
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":2")),
        "ordinal 2 (AAC) sends selectTrack index 2: {sent:?}"
    );
}

/// Startup settle over fused lists: a pre-play pick of ordinal 1 (duplicate
/// PIDs in `sourceInfo`, the shape that used to decline `NoMatch` and stop
/// into the handoff) sends `selectTrack` index 1 through the glue's settle
/// and lands on `trackSelected` — no decline, no stop.
#[test]
fn fused_startup_pick_sends_select_by_ordinal_without_declining() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::reset_player_control_for_test(&ps);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":257},{"codec":"AAC","channels":2,"language":"en","pid":257}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    SHARED.desired_audio_idx.store(1, Relaxed);
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 30);
    assert!(matches!(outcome, UriPumpOutcome::Live), "settled by sending, no handoff stop");
    assert!(session.tracks_follow_source(), "premise: the fused list");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "the startup settle selects service index 1: {sent:?}"
    );
    assert!(
        !sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop for a fused startup pick"
    );
    assert_eq!(session.selected_audio(), Some(0), "sent is not landed");
    SHARED.desired_audio_idx.store(-1, Relaxed);
    let select = session.client_mut().transport().request_of("selectTrack");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 31);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 32);
    assert_eq!(session.selected_audio(), Some(1), "the startup pick lands on agreement");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff for a fused startup pick"
    );
}

/// A TRUE pre-play startup pick (the session has never been `Playing`):
/// `begin` + the startup handshake armed, the device's event order
/// (`audioInfo` single BEFORE `sourceInfo`), pick ordinal 1 staged. No
/// `play` may leave before the glue's settle sends `selectTrack` AND the
/// service confirms it with `trackSelected` — and no T8 speaks before that
/// confirmation either.
#[test]
fn fused_preplay_pick_waits_for_select_confirmation_before_play() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun_with_resume(90_000_000_000, None, None);
    session.require_startup_audio_settle();
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    assert_eq!(session.state(), SessionState::WindowReady, "premise: load sent");
    let load = session.client_mut().transport().request_of("load");
    session.client_mut().transport().queue(
        load,
        "load",
        r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 11);
    assert_eq!(session.state(), SessionState::Loaded, "premise: loaded, never played");
    let sub = session.client_mut().transport().request_of("subscribe");
    // Device order: the single-track audioInfo lands a poll BEFORE sourceInfo.
    SHARED.desired_audio_idx.store(1, Relaxed);
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    let before_log = eventlog_len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 12);
    assert!(matches!(outcome, UriPumpOutcome::Live), "waiting for sourceInfo");
    assert_eq!(session.tracks().len(), 1, "premise: bare single report, not yet fused");
    assert!(!session.tracks_follow_source(), "premise: nothing to fuse onto yet");
    assert!(session.awaiting_startup_audio(), "premise: handshake still open");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "no play before the mapping can even run"
    );
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"audioTrackInfo":[{"codec":"dts","channels":8,"language":"en","pid":-1},{"codec":"ac3","channels":2,"language":"en","pid":-1},{"codec":"ac3","channels":2,"language":"en","pid":-1}]}],"mediaId":"m1"}}"#,
    );
    let outcome = pump(&mut ps, &mut session, &mut glue, 13);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the settle sends in place, no stop");
    assert!(session.tracks_follow_source(), "the late sourceInfo fused the report");
    assert_eq!(session.tracks().len(), 3, "premise: three source rows");
    assert!(
        session
            .client_mut()
            .transport()
            .sent
            .iter()
            .any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "the startup settle sent selectTrack index 1"
    );
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "still no play: the sent selection has not been confirmed"
    );
    assert_eq!(session.selected_audio(), Some(0), "sent is not landed");
    let tail = eventlog_tail_from(before_log);
    assert!(!tail.contains("audio confirmed"), "no premature T8: {tail:?}");
    assert!(!tail.contains("map declined"), "no map decline on the fused startup: {tail:?}");
    let outcome = pump(&mut ps, &mut session, &mut glue, 14);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "no play while the selection verification is in flight"
    );
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 15);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "the ack alone does not release play"
    );
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 16);
    assert_eq!(session.selected_audio(), Some(1), "trackSelected confirmed the pre-play pick");
    assert!(
        session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "play follows select + confirmation, in that order"
    );
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff for a fused pre-play pick"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("audio confirmed index=1 want=ac3/2.0 got=ac3/2.0 via=trackselected"),
        "T8 speaks once, on the confirmation: {tail:?}"
    );
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// Hot switch through the pump's route claim over fused lists, twice in a
/// row with NO control reset between the claims (the blocking review defect:
/// the first claim used to finish `Prepared`, after which
/// `claim_route_action()` returned `None` for the rest of the play). Each
/// claim closes in place — `pending_route_start()` is `None` right after —
/// sends its `selectTrack` by ordinal and speaks the switch-sent line. A
/// different route action afterwards is still claimable (and rejected by the
/// URI lane), an out-of-range pick declines in the closed vocabulary, and an
/// unset mailbox (-1) closes quietly.
#[test]
fn hot_switch_claims_close_in_place_and_repeat_without_reset() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":257},{"codec":"AAC","channels":2,"language":"en","pid":257}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert_eq!(session.state(), SessionState::Playing, "premise: playing");
    assert_eq!(session.selected_audio(), Some(0), "premise: track 0 playing");
    crate::route::reset_player_control_for_test(&ps);
    SHARED.desired_audio_idx.store(1, Relaxed);
    crate::route::request_user_route_intent(
        &ps,
        crate::route::UserRouteIntent::NativeAudioReload,
    );
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 31);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the claim is serviced in place");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "the claimed hot switch selects service index 1: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("player: TV-player audio switch sent"),
        "the switch-sent line: {tail:?}"
    );
    assert_eq!(
        SHARED.desired_audio_idx.load(Relaxed),
        1,
        "no displaced pick rewrote the mailbox"
    );
    assert!(
        crate::route::pending_route_start().is_none(),
        "the claim closed in place: no Prepared start left pending"
    );
    // Land the first selection, then claim AGAIN with no control reset in
    // between: under the defect this second claim was never serviced.
    let select = session.client_mut().transport().request_of("selectTrack");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 32);
    assert_eq!(session.selected_audio(), Some(0), "the ack alone does not land it");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 33);
    assert_eq!(session.selected_audio(), Some(1), "the first claimed switch landed");
    // The confirmation resumed play; the service's `playing` returns the
    // session to Playing, where the next claim is serviced.
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 34);
    assert_eq!(session.state(), SessionState::Playing, "premise: playing again");
    SHARED.desired_audio_idx.store(2, Relaxed);
    crate::route::request_user_route_intent(
        &ps,
        crate::route::UserRouteIntent::NativeAudioReload,
    );
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 35);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the second claim is serviced in place");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":2")),
        "the second claimed hot switch selects service index 2: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("player: TV-player audio switch sent"),
        "the second switch-sent line: {tail:?}"
    );
    assert!(
        crate::route::pending_route_start().is_none(),
        "the second claim also closed in place"
    );
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 36);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":2},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 37);
    assert_eq!(session.selected_audio(), Some(2), "the second claimed switch landed");
    // As after the first landing, the resumed play reports `playing` before
    // the next claim is serviced.
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 38);
    assert_eq!(session.state(), SessionState::Playing, "premise: playing again");
    // A different route action is still claimable after the URI claims (and
    // is rejected by this lane, settling straight back to Stable).
    SHARED.desired_audio_idx.store(-1, Relaxed);
    crate::route::request_user_route_intent(&ps, crate::route::UserRouteIntent::Retranscode);
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 39);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the other claim is serviced too");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        !sent.iter().any(|(_, m, _)| m == "selectTrack"),
        "a rejected route change sends no selectTrack: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("player: route change declined during TV-player play"),
        "the rejection is spoken: {tail:?}"
    );
    assert!(
        crate::route::pending_route_start().is_none(),
        "the rejected claim left nothing pending"
    );
    // An out-of-range staged pick: declined in the existing closed sentence,
    // nothing sent, claim still closed in place.
    SHARED.desired_audio_idx.store(9, Relaxed);
    crate::route::request_user_route_intent(
        &ps,
        crate::route::UserRouteIntent::NativeAudioReload,
    );
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 40);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the out-of-range claim closes in place");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        !sent.iter().any(|(_, m, _)| m == "selectTrack"),
        "an out-of-range pick sends no selectTrack: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("player: TV-player audio track mapping declined (no-match)"),
        "the out-of-range decline is spoken, not discarded mutely: {tail:?}"
    );
    assert!(
        crate::route::pending_route_start().is_none(),
        "the declined claim left nothing pending"
    );
    // Mailbox unset (-1): nothing asked, nothing sent, nothing declined.
    SHARED.desired_audio_idx.store(-1, Relaxed);
    crate::route::request_user_route_intent(
        &ps,
        crate::route::UserRouteIntent::NativeAudioReload,
    );
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 41);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the unset claim closes quietly");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        !sent.iter().any(|(_, m, _)| m == "selectTrack"),
        "an unset pick sends no selectTrack: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(!tail.contains("audio switch sent"), "no sent line: {tail:?}");
    assert!(!tail.contains("mapping declined"), "no spurious decline: {tail:?}");
    assert!(!tail.contains("map declined"), "no T6 decline: {tail:?}");
    assert_eq!(session.selected_audio(), Some(2), "the declined claims changed nothing");
    assert!(crate::route::pending_route_start().is_none());
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

fn carried_audio(sid: i64, ordinal: i32, codec: &str, channels: i64) -> crate::route::CarriedAudio {
    crate::route::CarriedAudio {
        sid,
        ordinal,
        codec: codec.to_string(),
        channels,
        can_normalize_loudness: false,
        immersive: false,
    }
}

/// Projection honesty, scenario (a): a pick is committed to `ps` by
/// `commit_audio_selection` BEFORE the claim runs. The first pick (ordinal
/// 1) is sent and its projection commits; a second pick (ordinal 2) staged
/// while the first selection is still in flight declines `Busy` — its claim
/// must close `Rejected`, leaving `ps.cur_audio`, `stream_acodec` and the
/// shared mailbox on track 1, the track that actually lands.
#[test]
fn claim_double_pick_decline_restores_landed_track_projection() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"dts","channels":8,"language":"en","pid":-1},{"codec":"ac3","channels":6,"language":"en","pid":-1},{"codec":"aac","channels":2,"language":"en","pid":-1}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert_eq!(session.selected_audio(), Some(0), "premise: track 0 playing");
    let t0 = carried_audio(10, 0, "ac3", 6);
    let t1 = carried_audio(11, 1, "aac", 2);
    let t2 = carried_audio(12, 2, "eac3", 6);
    // Baseline: track 0 is the applied projection (the pick that queued it is
    // spent by the reset, its facts stand as the applied ones).
    crate::route::commit_audio_selection(&mut ps, t0);
    crate::route::reset_player_control_for_test(&ps);
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 0, "premise: applied track 0");
    // Pick 1: staged into ps by the commit, then the claim sends it.
    crate::route::commit_audio_selection(&mut ps, t1);
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 1, "premise: pick 1 staged in ps");
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 31);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "pick 1 sent selectTrack index 1: {sent:?}"
    );
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 1, "a sent pick commits its projection");
    assert_eq!(crate::route::stream_acodec(&ps), "aac");
    assert_eq!(SHARED.desired_audio_idx.load(Relaxed), 1);
    assert!(crate::route::pending_route_start().is_none());
    // Pick 2 while pick 1 is still in flight: staged in ps, then declined.
    crate::route::commit_audio_selection(&mut ps, t2);
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 2, "premise: pick 2 staged in ps");
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 32);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        !sent.iter().any(|(_, m, _)| m == "selectTrack"),
        "the busy pick 2 sent nothing: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("player: TV-player audio track mapping declined (no-match)"),
        "the decline is spoken: {tail:?}"
    );
    assert_eq!(
        crate::route::cur_audio_ordinal(&ps),
        1,
        "the refused pick's projection was restored to the in-flight track"
    );
    assert_eq!(crate::route::stream_acodec(&ps), "aac", "stream_acodec restored with it");
    assert_eq!(
        SHARED.desired_audio_idx.load(Relaxed),
        1,
        "the mailbox is back on the track actually playing"
    );
    assert!(crate::route::pending_route_start().is_none());
    // Track 1 is what lands.
    let select = session.client_mut().transport().request_of("selectTrack");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 33);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 34);
    assert_eq!(session.selected_audio(), Some(1), "track 1 is playing");
    assert_eq!(
        crate::route::cur_audio_ordinal(&ps),
        1,
        "menu/timeline name the track that actually landed"
    );
}

/// Scenario (b): a same-descriptor pick on an EXPLICIT list is skipped by
/// the verified select (nothing sent, current track kept). Its claim must
/// close `Rejected` — `ps.cur_audio` stays on the track still playing, not
/// on the skipped target the commit staged.
#[test]
fn claim_same_descriptor_skip_on_explicit_list_restores_current_audio() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"language":"en","pid":256},{"index":1,"codec":"AAC","channels":2,"language":"en","pid":257}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2,"pid":256},{"index":1,"codec":"AAC","channels":2,"pid":257}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(!session.tracks_follow_source(), "premise: explicit list");
    let t0 = carried_audio(20, 0, "aac", 2);
    let t1 = carried_audio(21, 1, "aac", 2);
    crate::route::commit_audio_selection(&mut ps, t0);
    crate::route::reset_player_control_for_test(&ps);
    crate::route::commit_audio_selection(&mut ps, t1);
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 1, "premise: pick 1 staged in ps");
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 31);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        !sent.iter().any(|(_, m, _)| m == "selectTrack"),
        "the same-descriptor skip sent nothing: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(!tail.contains("audio switch sent"), "a skip is never logged sent: {tail:?}");
    assert_eq!(
        crate::route::cur_audio_ordinal(&ps),
        0,
        "the skipped pick's projection was restored to the playing track"
    );
    assert_eq!(SHARED.desired_audio_idx.load(Relaxed), 0, "the mailbox followed");
    assert_eq!(session.selected_audio(), Some(0), "track 0 is still the playing one");
    assert!(crate::route::pending_route_start().is_none());
}

/// Scenario (c) end-to-end through the claim: on a FUSED list, picking the
/// second of two identical-descriptor tracks (the device's AC3 pair) sends
/// by ordinal through `service_route_claim`, logs the sent line, commits
/// the pick's projection, and lands on `trackSelected`.
#[test]
fn claim_fused_same_descriptor_pick_commits_and_sends() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"dts","channels":8,"language":"en","pid":-1},{"codec":"ac3","channels":2,"language":"en","pid":-1},{"codec":"ac3","channels":2,"language":"en","pid":-1}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    let t0 = carried_audio(30, 0, "ac3", 6);
    let t1 = carried_audio(31, 1, "aac", 2);
    let t2 = carried_audio(32, 2, "aac", 2);
    crate::route::commit_audio_selection(&mut ps, t0);
    crate::route::reset_player_control_for_test(&ps);
    // Pick AC3 #1 through the claim.
    crate::route::commit_audio_selection(&mut ps, t1);
    let before = session.client_mut().transport().sent.len();
    pump(&mut ps, &mut session, &mut glue, 31);
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "claim 1 sent selectTrack index 1: {sent:?}"
    );
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 1, "claim 1 committed track 1");
    let select = session.client_mut().transport().request_of("selectTrack");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 32);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 33);
    assert_eq!(session.selected_audio(), Some(1));
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 34);
    assert_eq!(session.state(), SessionState::Playing, "premise: playing AC3 #1");
    // Pick AC3 #2 (same descriptor) through the claim: sent, committed, landed.
    crate::route::commit_audio_selection(&mut ps, t2);
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    pump(&mut ps, &mut session, &mut glue, 35);
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":2")),
        "the fused same-descriptor claim sent selectTrack index 2: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("player: TV-player audio switch sent"),
        "the sent line spoken for the real send: {tail:?}"
    );
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 2, "claim 2 committed track 2");
    assert!(crate::route::pending_route_start().is_none());
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 36);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":2},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 37);
    assert_eq!(session.selected_audio(), Some(2), "AC3 #2 landed by index");
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 2);
}

/// Scenario (d): the mailbox names the track already playing. The claim
/// closes in place (`Kept` commits, since the target IS the playing track),
/// sends nothing, logs no sent line, and leaves the projection coherent.
#[test]
fn claim_already_selected_pick_commits_without_sending() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"dts","channels":8,"language":"en","pid":-1},{"codec":"ac3","channels":6,"language":"en","pid":-1},{"codec":"aac","channels":2,"language":"en","pid":-1}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    let t0 = carried_audio(40, 0, "ac3", 6);
    crate::route::commit_audio_selection(&mut ps, t0.clone());
    crate::route::reset_player_control_for_test(&ps);
    // Re-pick the very track that is playing.
    crate::route::commit_audio_selection(&mut ps, t0);
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 31);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        !sent.iter().any(|(_, m, _)| m == "selectTrack"),
        "an already-selected pick sends nothing: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(!tail.contains("audio switch sent"), "no sent line for a kept track: {tail:?}");
    assert_eq!(crate::route::cur_audio_ordinal(&ps), 0, "the playing track stands");
    assert_eq!(SHARED.desired_audio_idx.load(Relaxed), 0);
    assert_eq!(session.selected_audio(), Some(0));
    assert!(crate::route::pending_route_start().is_none(), "closed in place");
}

/// The device sequence (§1.1): `sourceInfo` + single-track `audioInfo` land
/// in a poll *before* `loadCompleted`, with the startup handshake armed.
/// The `loadCompleted` poll must not send `play` (the glue settles between
/// polls, after the session's own poll); the settle maps ordinal 0 to the
/// already-selected track, and only the *next* poll sends `play` — with the
/// deferred T8 speaking the fused descriptor exactly once, after the
/// mapping, never `other/n`.
#[test]
fn device_sequence_holds_play_until_startup_mapping_settles() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun_with_resume(90_000_000_000, None, None);
    session.require_startup_audio_settle();
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    assert_eq!(session.state(), SessionState::WindowReady, "load sent");
    let load = session.client_mut().transport().request_of("load");
    session
        .client_mut()
        .transport()
        .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 11);
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}],"mediaId":"m1"}}"#,
    );
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    let before = eventlog_len();
    pump(&mut ps, &mut session, &mut glue, 12);
    assert_eq!(session.tracks().len(), 3, "premise: expanded before loadCompleted");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "no play before loadCompleted"
    );
    assert!(
        !eventlog_tail_from(before).contains("audio confirmed"),
        "no T8 before loadCompleted + mapping"
    );
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"loadCompleted":true,"mediaId":"m1"}"#);
    SHARED.desired_audio_idx.store(0, Relaxed);
    pump(&mut ps, &mut session, &mut glue, 13);
    assert_eq!(session.state(), SessionState::Loaded, "loadCompleted landed after audioInfo");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "the loadCompleted poll sent no play: the glue settles after the poll"
    );
    assert!(
        !eventlog_tail_from(before).contains("audio confirmed"),
        "no T8 in the loadCompleted poll either"
    );
    // The glue settled during pump 13 (ordinal 0 already selected); the
    // next poll may play, and the deferred T8 speaks once, fused.
    pump(&mut ps, &mut session, &mut glue, 14);
    assert!(
        session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "play follows the settled mapping"
    );
    let tail = eventlog_tail_from(before);
    assert_eq!(
        tail.matches("audio confirmed index=0 want=dts-x/7.1 got=dts-x/7.1 via=audioinfo")
            .count(),
        1,
        "exactly one fused T8, after the mapping: {tail:?}"
    );
    assert!(!tail.contains("other/n"), "never the bare report's descriptor: {tail:?}");
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// The resumed-play device sequence through the pump (resume=833749 armed):
/// loadCompleted -> audioInfo -> `play` (no seek anywhere) -> `playing` ->
/// the resume seek -> attributed seekDone + a sample near the target ->
/// `Playing`, with exactly one play. The pre-fix order (seek in `Loaded`
/// before play) timed out at 15 s on the device and handed off to the feed.
#[test]
fn resume_sequence_plays_then_seeks_through_the_pump() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun_with_resume(90_000_000_000, Some(833_749), None);
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    assert_eq!(session.state(), SessionState::WindowReady, "premise: load sent");
    let load = session.client_mut().transport().request_of("load");
    session.client_mut().transport().queue(
        load,
        "load",
        r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 11);
    assert_eq!(session.state(), SessionState::Loaded, "premise: loaded, resume armed");
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 12);
    pump(&mut ps, &mut session, &mut glue, 13);
    let sent = &session.client_mut().transport().sent;
    assert!(sent.iter().any(|(_, m, _)| m == "play"), "play sent after audioInfo: {sent:?}");
    assert!(
        !sent.iter().any(|(_, m, _)| m == "seek"),
        "no seek before play/playing, however long the resume is: {sent:?}"
    );
    let play = session.client_mut().transport().request_of("play");
    session
        .client_mut()
        .transport()
        .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 20);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "seek"),
        "still no seek: `playing` has not landed"
    );
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 21);
    assert_eq!(session.state(), SessionState::Seeking, "playing sends the resume seek");
    let sent = &session.client_mut().transport().sent;
    assert!(
        sent.iter().any(|(_, m, p)| m == "seek" && p.contains("\"position\":833749")),
        "the seek targets the resume position: {sent:?}"
    );
    let play_at = sent.iter().position(|(_, m, _)| m == "play").expect("play sent");
    let seek_at = sent.iter().position(|(_, m, _)| m == "seek").expect("seek sent");
    assert!(play_at < seek_at, "call order is play before seek");
    // A pre-seek sample near 0 is discarded, not confirmed.
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"currentTime":0,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 22);
    assert_eq!(session.state(), SessionState::Seeking);
    assert_eq!(session.clock().confirmed_ms(), None, "the pre-seek 0 was discarded");
    let seek = session.client_mut().transport().request_of("seek");
    session
        .client_mut()
        .transport()
        .queue(seek, "seek", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 23);
    assert_eq!(session.state(), SessionState::Seeking, "the ack alone lands nothing");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":833200}"#);
    let outcome = pump(&mut ps, &mut session, &mut glue, 24);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the landing plays on in place");
    assert_eq!(session.state(), SessionState::Playing, "seekDone + sample near target lands");
    assert_eq!(session.clock().confirmed_ms(), Some(833_200));
    let sent = &session.client_mut().transport().sent;
    assert_eq!(
        sent.iter().filter(|(_, m, _)| m == "play").count(),
        1,
        "no second play after the resume landing: {sent:?}"
    );
    assert_eq!(
        sent.iter().filter(|(_, m, _)| m == "seek").count(),
        1,
        "exactly the one resume seek: {sent:?}"
    );
}

/// With a carried pick and no `sourceInfo` ever arriving, the play waits
/// (handshake open, glue cannot map) and the loaded deadline hands off with
/// `play-timeout` — no hang, no unmapped default play.
#[test]
fn startup_mapping_waits_for_source_info_then_times_out() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun_with_resume(90_000_000_000, None, None);
    session.require_startup_audio_settle();
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    let load = session.client_mut().transport().request_of("load");
    session.client_mut().transport().queue(
        load,
        "load",
        r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 11);
    assert_eq!(session.state(), SessionState::Loaded, "premise: loaded at t=11");
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
    );
    SHARED.desired_audio_idx.store(0, Relaxed);
    let outcome = pump(&mut ps, &mut session, &mut glue, 12);
    assert!(matches!(outcome, UriPumpOutcome::Live), "waiting for sourceInfo");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "no play while the mapping cannot run"
    );
    let outcome = pump(&mut ps, &mut session, &mut glue, 11 + PLAY_TIMEOUT_MS + 1);
    assert!(
        matches!(outcome, UriPumpOutcome::HandedOff { .. }),
        "the awaiting deadline hands off, no hang"
    );
    assert_eq!(session.state(), SessionState::HandedOff);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "never played unmapped"
    );
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// `sourceInfo` never arrives and no pick is carried (server default): the
/// settle closes the handshake on the `audioInfo` list alone — T8 speaks
/// that list's descriptor and the play proceeds. No infinite block.
#[test]
fn server_default_without_source_info_plays_on_audio_info_list() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun_with_resume(90_000_000_000, None, None);
    session.require_startup_audio_settle();
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    let load = session.client_mut().transport().request_of("load");
    session.client_mut().transport().queue(
        load,
        "load",
        r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 11);
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
    );
    let before = eventlog_len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 12);
    assert!(matches!(outcome, UriPumpOutcome::Live), "default settle closes the handshake");
    assert!(!session.awaiting_startup_audio(), "handshake closed without sourceInfo");
    pump(&mut ps, &mut session, &mut glue, 13);
    assert!(
        session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "the default play proceeds on the audioInfo list"
    );
    let tail = eventlog_tail_from(before);
    assert!(
        tail.contains("audio confirmed index=0 want=aac/2.0 got=aac/2.0 via=audioinfo"),
        "T8 from the available list: {tail:?}"
    );
    assert!(!tail.contains("other/n"), "{tail:?}");
}

/// A refused `select_audio` is not settled: busy (a selection for another
/// track already in flight) declines with `NoMatch` and sends nothing,
/// leaving the current selection untouched — while the same-descriptor
/// skip on an explicit list (T7 skipped, PID-disambiguated duplicates)
/// stays the settled keep-current outcome. On a fused list the
/// same-descriptor row is SENT instead (see
/// `fused_same_descriptor_switch_sends_by_ordinal_and_confirms`).
#[test]
fn refused_select_audio_declines_unless_same_descriptor() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":257},{"codec":"AC3","channels":6,"language":"en","pid":258},{"codec":"AAC","channels":2,"language":"en","pid":259}]}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert_eq!(session.tracks().len(), 3, "premise: fused");
    switch_audio_uri(&ps, &mut session, 1, 100).expect("first switch sends");
    let selects = |s: &mut TestSession| {
        s.client_mut()
            .transport()
            .sent
            .iter()
            .filter(|(_, m, _)| m == "selectTrack")
            .count()
    };
    let sent_before = selects(&mut session);
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 2, 101),
        Err(TrackMapError::NoMatch),
        "busy behind another selection is a decline, not a settle"
    );
    assert_eq!(selects(&mut session), sent_before, "nothing sent for the refused switch");
    assert_eq!(session.selected_audio(), Some(0), "still on the previous track, unsettled");

    // Same-descriptor on an EXPLICIT list (PID-disambiguated duplicates: the
    // map is forced by PID, then the verified select skips): the settled
    // keep-current outcome, nothing sent.
    let (mut ps2, mut dup, mut glue2) = playing_session(90_000_000_000);
    queue_tracks(
        &mut dup,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"language":"en","pid":256},{"index":1,"codec":"AAC","channels":2,"language":"en","pid":257}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2,"pid":256},{"index":1,"codec":"AAC","channels":2,"pid":257}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps2, &mut dup, &mut glue2, 30);
    assert!(!dup.tracks_follow_source(), "premise: explicit list, not fused");
    let before = dup.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps2, &mut dup, 1, 100),
        Ok(super::uri_route::AudioSwitchOutcome::SkippedSameDescriptor),
        "the same-descriptor skip is its own outcome on an explicit list"
    );
    assert!(
        !dup.client_mut().transport().sent[before..]
            .iter()
            .any(|(_, m, _)| m == "selectTrack"),
        "nothing sent for a same-descriptor switch"
    );
}

/// The device's real file shape (webOS 25 capture): `dts 8ch pid:-1` plus
/// two `ac3 2ch pid:-1` tracks, single-track `audioInfo`. On the FUSED list
/// the ordinal the service already plays settles `Kept` with nothing sent,
/// and switching between the two identical-descriptor AC3 rows SENDS the
/// row index — the row index is the identity on a fused list and
/// `trackSelected` confirms that exact index, so the same-descriptor veto
/// (an explicit-list rule) does not apply. Each switch lands only on its
/// `trackSelected`; no handoff anywhere.
#[test]
fn fused_same_descriptor_switch_sends_by_ordinal_and_confirms() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"dts","channels":8,"language":"en","pid":-1},{"codec":"ac3","channels":2,"language":"en","pid":-1},{"codec":"ac3","channels":2,"language":"en","pid":-1}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert_eq!(session.tracks().len(), 3, "premise: expanded onto the source rows");
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert!(session.tracks().iter().all(|t| t.pid.is_none()), "premise: pid:-1 sanitized");
    assert!(session.tracks()[0].selected);
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 0, 100),
        Ok(super::uri_route::AudioSwitchOutcome::Kept),
        "already-selected ordinal, duplicates or not"
    );
    assert!(
        !session.client_mut().transport().sent[before..]
            .iter()
            .any(|(_, m, _)| m == "selectTrack"),
        "nothing sent for the already-selected ordinal"
    );
    let attempt = session.attempt();
    let sub = session.client_mut().transport().request_of("subscribe");
    // DTS (0) -> AC3 #1 (1): descriptors differ, the ordinary fused switch.
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 1, 101),
        Ok(super::uri_route::AudioSwitchOutcome::Sent),
        "ordinal 1 is sent"
    );
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "ordinal 1 sends selectTrack index 1: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains(&format!("uri#{attempt}: select sent kind=audio index=1")),
        "T7 sent for ordinal 1: {tail:?}"
    );
    assert_eq!(session.selected_audio(), Some(0), "sent is not landed");
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 102);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 103);
    assert_eq!(session.selected_audio(), Some(1), "trackSelected landed AC3 #1");
    // The confirmation resumed the play; the service's `playing` puts the
    // session back in Playing, where a further switch is selectable.
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 104);
    assert_eq!(session.state(), SessionState::Playing, "premise: playing again");
    // AC3 #1 (1) -> AC3 #2 (2): SAME descriptor. On the fused list this sends
    // index 2 and confirms by the attributed index — the switch the device
    // file always needed and the same-descriptor veto used to swallow.
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 2, 105),
        Ok(super::uri_route::AudioSwitchOutcome::Sent),
        "the same-descriptor fused row is sent, not skipped"
    );
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":2")),
        "ordinal 2 sends selectTrack index 2 despite the identical descriptor: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains(&format!("uri#{attempt}: select sent kind=audio index=2")),
        "T7 sent for ordinal 2: {tail:?}"
    );
    assert!(
        !tail.contains("select skipped"),
        "no same-descriptor skip on the fused list: {tail:?}"
    );
    assert!(!tail.contains("map declined"), "no map decline over the fused list: {tail:?}");
    assert_eq!(session.selected_audio(), Some(1), "sent is not landed");
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 106);
    let before_log = eventlog_len();
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":2},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 107);
    assert_eq!(session.selected_audio(), Some(2), "trackSelected landed AC3 #2 by index");
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("audio confirmed index=2 want=ac3/2.0 got=ac3/2.0 via=trackselected"),
        "T8 confirmed AC3 #2 by its index: {tail:?}"
    );
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff anywhere in the same-descriptor fused switches"
    );
}

/// The typed `select_audio` answer, at the switch level: track 0 (DTS) is
/// playing, track 1 (AC3) is in flight (`pending_select`), and the pick
/// asks for track 2 (DTS again — the current track's descriptor). It must
/// DECLINE `NoMatch`, never settle Ok as a same-descriptor keep-current:
/// the pending AC3 selection is what lands next, and the pick-2 claim must
/// not be read as the track now playing.
#[test]
fn busy_pending_selection_declines_same_descriptor_pick_instead_of_settling() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"DTS:X","channels":8,"language":"en","pid":-1},{"codec":"AC3","channels":6,"language":"en","pid":-1},{"codec":"DTS:X","channels":8,"language":"en","pid":-1}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert_eq!(session.selected_audio(), Some(0), "premise: DTS playing");
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 1, 100),
        Ok(super::uri_route::AudioSwitchOutcome::Sent),
        "premise: the AC3 selection is in flight"
    );
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 2, 101),
        Err(TrackMapError::NoMatch),
        "busy behind the AC3 flight declines, same descriptor or not"
    );
    assert!(
        !session.client_mut().transport().sent[before..]
            .iter()
            .any(|(_, m, _)| m == "selectTrack"),
        "the declined pick sent nothing"
    );
    assert_eq!(session.selected_audio(), Some(0), "still settling, nothing declared landed");
    // The in-flight AC3 selection is what lands — not the declined DTS pick.
    let select = session.client_mut().transport().request_of("selectTrack");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 102);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 103);
    assert_eq!(session.selected_audio(), Some(1), "the pending AC3 landed, not the DTS pick");
}

/// The startup decline used to repeat every poll until the release settled
/// (the `map declined` spam on the device log): the settle is done once the
/// first decline stops the play, and the pump runs no glue at all while the
/// session is closing — so across several polls *during* the release (here
/// the release only confirms after 3 transport polls) one attempt emits
/// exactly one T6 line, one `player:` decline line, and sends exactly one
/// stop.
#[test]
fn a_startup_map_decline_emits_one_t6_and_one_stop() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    session.client_mut().transport().release_after_polls = 3;
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"AAC","channels":2,"language":"en"},{"index":1,"codec":"AAC","channels":2,"language":"en"}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2},{"index":1,"codec":"AAC","channels":2}],"mediaId":"m1"}}"#,
    );
    SHARED.desired_audio_idx.store(1, Relaxed);
    let attempt = session.attempt();
    let before = eventlog_len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 30);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the decline stops the play this frame");
    // The release is still in flight: the pump must not re-run the settle.
    for now in [31, 32] {
        let outcome = pump(&mut ps, &mut session, &mut glue, now);
        assert!(matches!(outcome, UriPumpOutcome::Live), "closing, no glue at t={now}");
    }
    let outcome = pump(&mut ps, &mut session, &mut glue, 33);
    assert!(
        matches!(outcome, UriPumpOutcome::HandedOff { reason: RuntimeReason::MapAmbiguous, .. }),
        "the one handoff carries the precise reason"
    );
    let outcome = pump(&mut ps, &mut session, &mut glue, 34);
    assert!(matches!(outcome, UriPumpOutcome::Ended), "and no second handoff");
    let tail = eventlog_tail_from(before);
    let needle = format!("uri#{attempt}: map declined");
    assert_eq!(
        tail.matches(needle.as_str()).count(),
        1,
        "exactly one T6 decline per attempt: {tail:?}"
    );
    assert_eq!(
        tail.matches("audio track mapping declined").count(),
        1,
        "exactly one player decline line per attempt: {tail:?}"
    );
    assert_eq!(
        session
            .client_mut()
            .transport()
            .sent
            .iter()
            .filter(|(_, m, _)| m == "unload")
            .count(),
        1,
        "exactly one stop per attempt"
    );
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// The T15 basis is gathered from measured facts only: the patch marker and
/// the sound output's class. EDID stays unclaimed (`edid=n`) until a measured
/// signal exists — the serializer refuses to print otherwise.
#[test]
fn expectation_basis_reads_patch_and_sound_output() {
    use nj_platform::tv::uri::diag::{ExpectationBasis, SoundOut, UriDiag};
    let basis = |label: &str, patch: bool| super::uri_route::expectation_basis_for(label, patch);
    assert_eq!(
        basis("external_arc_sound_alive", true),
        ExpectationBasis { patch: true, edid_dts: false, out: SoundOut::Earc }
    );
    assert_eq!(
        basis("external_optical", false),
        ExpectationBasis { patch: false, edid_dts: false, out: SoundOut::Optical }
    );
    assert_eq!(basis("tv_speaker", false).out, SoundOut::Tv);
    assert_eq!(basis("unknown", false).out, SoundOut::Unknown);
    assert_eq!(basis("", false).out, SoundOut::Unknown);
    let line = UriDiag::Expectation {
        attempt: 1,
        audio: "dts",
        basis: basis("external_arc", true),
    }
    .serialize();
    assert_eq!(line, "uri#1: expectation audio=dts basis=patch=y,edid=n,out=earc");
}

/// A selected sidecar whose fetch fails during a URI play must not vanish
/// silently: the play hands off to the feed at the confirmed position. A
/// failure already known before the play declines it at the choice point.
#[test]
fn sidecar_fetch_failure_hands_off_to_the_feed() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();

    // Known before the play: the preparer declines, the feed arm takes it.
    let mut pre = embedded_sub_session(4, "srt");
    crate::route::commit_subtitle_selection(&mut pre, -1, 9, false);
    assert!(crate::route::subtitle_is_sidecar(&pre), "premise: the pick is a sidecar");
    super::sidecar::fail_selection_for_test(9);
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_with(
            &pre,
            recording_fetch(Rc::new(RefCell::new(Vec::new())), None),
        ),
        Err(super::uri_route::SubtitleDecline::FetchFailed),
        "a known-failed sidecar fetch declines the URI play before it starts"
    );

    // Fails during the play: the pump stops the play into its one handoff.
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::commit_subtitle_selection(&mut ps, -1, 9, false);
    assert!(crate::route::subtitle_is_sidecar(&ps));
    let outcome = pump(&mut ps, &mut session, &mut glue, 100);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the stop is sent this frame");
    let outcome = pump(&mut ps, &mut session, &mut glue, 101);
    match outcome {
        UriPumpOutcome::HandedOff { position_ms, reason } => {
            assert_eq!(reason, RuntimeReason::SubtitleUnobtainable);
            assert_eq!(
                position_ms,
                Some(5_000 - super::uri::session::PREPARE_FEED_BACKOFF_MS),
                "handed off at the confirmed position, not at 0"
            );
        }
        _ => panic!("expected the handoff to the feed"),
    }
    super::sidecar::reset();
}

/// A URI play publishes the coded raster the route measured, at play start (the very call
/// `start_uri_inner` makes), so the ASS surface places cues inside the picture: on a
/// 2.39:1 film the viewport letterboxes instead of degrading to full-frame 16:9. A route
/// that measured nothing publishes nothing — (0, 0) stands, nothing is invented.
#[test]
fn uri_play_publishes_the_video_raster() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    assert_eq!(SHARED.video_raster(), (0, 0), "premise: a fresh session knows no raster");

    let mut ps = crate::route::PlaybackSession::default();
    crate::route::set_stream_source_raster(&mut ps, 3840, 1608);
    super::uri_route::publish_uri_video_raster(&ps);
    assert_eq!(super::video_raster(), (3840, 1608), "the route's measured raster, published");
    let vp = super::video_viewport(1920, 1080);
    assert_eq!((vp.width, vp.height), (1920, 804), "letterboxed to the coded aspect");
    assert!(vp.height < 1080 && vp.y > 0, "cues land in the picture, not the black band");

    reset_shared();
    let bare = crate::route::PlaybackSession::default();
    super::uri_route::publish_uri_video_raster(&bare);
    assert_eq!(SHARED.video_raster(), (0, 0), "no measured raster, no invented one");
}

/// Premise helper for the hot-switch tests: a live URI play whose embedded track A
/// (sid 3, index 2) was installed with the renderer before the play, exactly as the
/// engine's pre-play prepare installed it. Returns ready for the pick below.
fn uri_play_with_embedded_a_installed() -> (crate::route::PlaybackSession, TestSession, UriGlue) {
    let (mut ps, session, glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!(
            "http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"
        ),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 3, 2, "srt");
    let a_srt = b"1\n00:00:01,000 --> 00:00:03,000\nAlpha first\n";
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_with(
            &ps,
            recording_fetch(Rc::new(RefCell::new(Vec::new())), Some(a_srt.to_vec())),
        ),
        Ok(()),
        "premise: track A installed before the play"
    );
    assert_eq!(super::sidecar::selected_stream_id(), Some(3));
    (ps, session, glue)
}

/// Switch the playing session to embedded track B (sid 5, index 4) the way the pick path
/// does — route commit (which drops A's facts), the pick's own frozen facts restored
/// (standing in for `commit_track`'s `set_carried_subtitle` from `TrackCommit.carried`,
/// graded end-to-end in `app::playback`'s own test), and the sidecar deselect an embedded
/// pick performs.
fn hot_switch_to_embedded_b(ps: &mut crate::route::PlaybackSession, restore_facts: bool) {
    crate::route::commit_subtitle_selection(ps, 1, 5, true);
    assert_eq!(crate::route::cur_sub(ps), None, "premise: the commit dropped A's facts");
    if restore_facts {
        crate::route::set_carried_subtitle_for_test(ps, 5, 4, "srt");
    }
    super::sidecar::deselect();
    assert_eq!(crate::player::desired_sub_idx(), 1, "premise: the demuxer ordinal is set");
    assert!(
        super::sidecar::ass_source(false).is_none(),
        "premise (the defect): nothing would draw B on a URI play without a reinstall"
    );
}

/// THE hot-switch case: an embedded pick made mid-play on a live URI play installs again,
/// in place — the play never stops, never hands off, and the renderer now holds B.
#[test]
fn embedded_hot_switch_installs_again_on_a_live_uri_play() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    hot_switch_to_embedded_b(&mut ps, true);

    let calls = Arc::new(Mutex::new(Vec::new()));
    let b_srt = b"1\n00:00:01,000 --> 00:00:03,000\nBravo hot switch\n";
    // The pipeline exposes no text tracks here: the pump's decision after
    // `sourceInfo` is the overlay fallback, started by this very check.
    queue_empty_source_info(&mut session, 99);
    super::uri_route::check_embedded_hot_switch_with(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), Some(b_srt.to_vec())),
    );
    assert!(
        pump_until_text_installed(&mut ps, &mut session, &mut glue, 5, 101),
        "the worker result installs on a later pump frame, never on the starting frame"
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt"), "srt".to_string())],
        "B fetched by its own planned server key"
    );
    assert_eq!(super::sidecar::selected_stream_id(), Some(5), "B is the installed selection");
    let script = installed_sidecar_script();
    assert!(script.contains("Bravo hot switch"), "B's cues reached the renderer: {script}");
    assert!(!script.contains("Alpha first"), "A is gone, not layered under B: {script}");
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was sent for a successful hot switch"
    );
    // And the production pump agrees the install landed: no prep, no handoff, still live.
    let outcome = pump(&mut ps, &mut session, &mut glue, 500);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the pump leaves the switched play alone");
    super::sidecar::reset();
}

/// The production shape of the same hot switch: `cur_rk` is the DECIMAL
/// ratingKey (as on the device) while the play URL names the GUID — the
/// reinstall must fetch the GUID endpoint, never `/Videos/{decimal}/…`.
#[test]
fn embedded_hot_switch_with_decimal_rating_key_fetches_the_guid_endpoint() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    let rk = crate::jf::ids::rating_key(SUB_ITEM);
    crate::route::set_cur_rk_for_test(&mut ps, &rk);
    assert_eq!(crate::route::cur_rk(&ps), rk, "premise: the decimal key is installed");
    hot_switch_to_embedded_b(&mut ps, true);

    let calls = Arc::new(Mutex::new(Vec::new()));
    let b_srt = b"1\n00:00:01,000 --> 00:00:03,000\nBravo decimal rk\n";
    queue_empty_source_info(&mut session, 99);
    super::uri_route::check_embedded_hot_switch_with(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), Some(b_srt.to_vec())),
    );
    assert!(
        pump_until_text_installed(&mut ps, &mut session, &mut glue, 5, 101),
        "the worker result installs on a later pump frame"
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt"), "srt".to_string())],
        "the hot-switch fetch rides the URL GUID, never the decimal cur_rk"
    );
    assert_eq!(super::sidecar::selected_stream_id(), Some(5), "B is the installed selection");
    assert!(installed_sidecar_script().contains("Bravo decimal rk"));
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    super::sidecar::reset();
}

/// The failure half: when the switched-to track cannot be obtained (fetch fails, or no
/// carried facts ride the pick at all), the play hands off to the feed at the confirmed
/// position — the one handoff, reason `subtitle-unobtainable` — instead of continuing
/// silent. The feed demuxer then draws the very track the viewer picked.
#[test]
fn embedded_hot_switch_failure_hands_off() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    hot_switch_to_embedded_b(&mut ps, true);
    let before = eventlog_len();

    let calls = Arc::new(Mutex::new(Vec::new()));
    queue_empty_source_info(&mut session, 99);
    super::uri_route::check_embedded_hot_switch_with(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), None),
    );
    // The failure surfaces from the worker at a pump poll, not on the
    // starting frame: pump until the one handoff lands.
    let mut outcome = pump(&mut ps, &mut session, &mut glue, 101);
    for step in 0..300_u64 {
        if matches!(outcome, UriPumpOutcome::HandedOff { .. }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        outcome = pump(&mut ps, &mut session, &mut glue, 102 + step);
    }
    assert_eq!(calls.lock().unwrap().len(), 1, "B's planned key was attempted exactly once");
    assert_eq!(super::sidecar::selected_stream_id(), None, "no partial install survives");
    match outcome {
        UriPumpOutcome::HandedOff { position_ms, reason } => {
            assert_eq!(reason, RuntimeReason::SubtitleUnobtainable);
            assert_eq!(
                position_ms,
                Some(5_000 - super::uri::session::PREPARE_FEED_BACKOFF_MS),
                "handed off at the confirmed position, not at 0"
            );
        }
        _ => panic!("expected the one handoff to the feed"),
    }
    let again = pump(&mut ps, &mut session, &mut glue, 500);
    assert!(matches!(again, UriPumpOutcome::Ended), "the handoff fired exactly once");
    let tail = eventlog_tail_from(before);
    assert_eq!(
        tail.matches("selected subtitle fetch failed").count(),
        1,
        "exactly one decline line for the one hot-switch failure:\n{tail}"
    );

    // No carried facts for the pick: fail closed BEFORE any fetch — a guessed codec must
    // never fetch the wrong track, so the play hands off untouched by the network.
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    hot_switch_to_embedded_b(&mut ps, false);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let b_srt = b"1\n00:00:01,000 --> 00:00:03,000\nBravo hot switch\n";
    super::uri_route::check_embedded_hot_switch_with(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), Some(b_srt.to_vec())),
    );
    assert!(calls.lock().unwrap().is_empty(), "no facts, no fetch: nothing is guessed");
    let outcome = pump(&mut ps, &mut session, &mut glue, 101);
    assert!(
        matches!(outcome, UriPumpOutcome::HandedOff { reason: RuntimeReason::SubtitleUnobtainable, .. }),
        "a fact-less hot switch still hands off, never vanishes"
    );
    super::sidecar::reset();
}

/// The PGS hot switch: an embedded PGS pick made mid-play on a live URI play
/// installs the overlay source in place — the play never stops (no `unload`,
/// no handoff), so Dolby Vision + DTS:X survive the pick. The fetch+parse run
/// on a worker: the starting frame installs nothing and blocks on nothing;
/// a later pump frame installs the worker's result (decoder included).
#[test]
fn embedded_pgs_hot_switch_installs_without_stopping_the_play() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    // Pick embedded B (sid 5, stream index 4) as a PGS track: the commit drops
    // A's facts and sets the render ordinal, the pick's own facts ride back in.
    crate::route::commit_subtitle_selection(&mut ps, 1, 5, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "pgs");
    super::sidecar::deselect();
    assert_eq!(crate::player::desired_sub_idx(), 1, "premise: the render ordinal is set");

    let calls = Arc::new(Mutex::new(Vec::new()));
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), Some(synthetic_pgs())),
        || true,
    );
    assert!(
        !super::uri::pgs::is_installed_for(&pgs_id(4, 5)),
        "the starting frame blocks on nothing and installs nothing itself"
    );
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was sent for a PGS hot switch"
    );
    assert!(
        pump_until_pgs_installed(&mut ps, &mut session, &mut glue, &pgs_id(4, 5), 101),
        "the worker result installs on a later pump frame"
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.pgs"), "pgs".to_string())],
        "B fetched once, by its own planned raw .pgs key, on the worker"
    );
    assert_eq!(super::sidecar::selected_stream_id(), None, "no text source shadows B");
    assert_eq!(session.state(), SessionState::Playing);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was ever sent"
    );
    // And the production pump agrees the install stands: no re-fetch (the
    // production fetch would decline here and hand off), play stays live.
    let outcome = pump(&mut ps, &mut session, &mut glue, 500);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the pump leaves the PGS play alone");
    assert_eq!(calls.lock().unwrap().len(), 1, "the .pgs stream was fetched exactly once");
}

/// PGS→PGS: starting the new track's fetch stops the OLD source on that very
/// frame — under the new pick's render ordinal the pump must never decode the
/// old track while the new one is in flight — and the new source installs
/// when its worker lands, still without stopping the play.
#[test]
fn pgs_to_pgs_hot_switch_stops_the_old_source_first() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    crate::route::commit_subtitle_selection(&mut ps, 1, 5, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "pgs");
    super::sidecar::deselect();
    let calls = Arc::new(Mutex::new(Vec::new()));
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), Some(synthetic_pgs())),
        || true,
    );
    assert!(pump_until_pgs_installed(&mut ps, &mut session, &mut glue, &pgs_id(4, 5), 101));
    assert!(super::uri::pgs::is_installed_for(&pgs_id(4, 5)), "premise: B installed");

    // Pick PGS track C (sid 7, stream index 6, render ordinal 2).
    crate::route::commit_subtitle_selection(&mut ps, 2, 7, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 7, 6, "pgs");
    super::sidecar::deselect();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        200,
        recording_fetch_arc(calls.clone(), Some(synthetic_pgs())),
        || true,
    );
    assert!(
        !super::uri::pgs::is_installed_for(&pgs_id(4, 5)),
        "the old source stopped on the pick frame, before any advance under the new ordinal"
    );
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(6, 7)), "C installs only from its worker result");
    assert_eq!(super::uri::pgs::advance(5_000_000_000), 0, "nothing decodes while C is in flight");
    assert!(pump_until_pgs_installed(&mut ps, &mut session, &mut glue, &pgs_id(6, 7), 201));
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(4, 5)), "B stays gone");
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was ever sent"
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[
            (format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.pgs"), "pgs".to_string()),
            (format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/6/0/Stream.pgs"), "pgs".to_string()),
        ],
        "each PGS pick fetched its own stream exactly once"
    );
}

/// PGS→text with a FAILING text fetch: starting the text worker stops the
/// PGS source on that very frame (no frame decodes PGS under the new
/// ordinal), and the worker's failure hands the play off once at a pump
/// poll, as any hot-switch failure does.
#[test]
fn pgs_to_text_fetch_failure_stops_the_source_immediately() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let installed_ps = embedded_sub_session(5, "pgs"); // sid 6
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_seamed(
            &installed_ps,
            recording_fetch(Rc::new(RefCell::new(Vec::new())), Some(synthetic_pgs())),
            || true,
        ),
        Ok(())
    );
    assert!(super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "premise: PGS installed");

    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::commit_subtitle_selection(&mut ps, 1, 5, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    super::sidecar::deselect();
    let calls = Arc::new(Mutex::new(Vec::new()));
    queue_empty_source_info(&mut session, 99);
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), None),
        || true,
    );
    assert!(
        !super::uri::pgs::is_installed_for(&pgs_id(5, 6)),
        "starting the text fetch stopped the PGS source on the pick frame"
    );
    assert_eq!(
        super::uri::pgs::advance(5_000_000_000),
        0,
        "no PGS cue can decode under the new pick's ordinal"
    );
    let mut outcome = pump(&mut ps, &mut session, &mut glue, 101);
    for step in 0..300_u64 {
        if matches!(outcome, UriPumpOutcome::HandedOff { .. }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        outcome = pump(&mut ps, &mut session, &mut glue, 102 + step);
    }
    assert_eq!(calls.lock().unwrap().len(), 1, "the text track was attempted once, on its worker");
    match outcome {
        UriPumpOutcome::HandedOff { reason, .. } => {
            assert_eq!(reason, RuntimeReason::SubtitleUnobtainable);
        }
        _ => panic!("the failed hot switch hands off exactly once"),
    }
    let again = pump(&mut ps, &mut session, &mut glue, 500);
    assert!(matches!(again, UriPumpOutcome::Ended), "the handoff fired exactly once");
}

/// No PGS decoder, no install: with the opener failing, the pre-play prepare
/// declines `FetchFailed` (feed draws the track) and a mid-play PGS pick's
/// worker result declines into the one handoff — never a silently empty
/// overlay logged as "installed".
#[test]
fn decoder_unavailable_declines_prepare_and_hot_switch() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let ps = embedded_sub_session(5, "pgs");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let prepared = super::uri_route::prepare_uri_subtitles_seamed(
        &ps,
        recording_fetch_arc(calls.clone(), Some(synthetic_pgs())),
        || false,
    );
    assert_eq!(prepared, Err(super::uri_route::SubtitleDecline::FetchFailed));
    assert_eq!(calls.lock().unwrap().len(), 1, "the stream was fetched before the gate");
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "nothing installed without a decoder");

    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    crate::route::commit_subtitle_selection(&mut ps, 1, 5, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "pgs");
    super::sidecar::deselect();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(synthetic_pgs())),
        || false,
    );
    let mut outcome = pump(&mut ps, &mut session, &mut glue, 101);
    for step in 0..300_u64 {
        if matches!(outcome, UriPumpOutcome::HandedOff { .. }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        outcome = pump(&mut ps, &mut session, &mut glue, 102 + step);
    }
    match outcome {
        UriPumpOutcome::HandedOff { reason, .. } => {
            assert_eq!(reason, RuntimeReason::SubtitleUnobtainable);
        }
        _ => panic!("a decoder-less PGS pick hands off, once"),
    }
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(4, 5)), "still nothing installed");
    let again = pump(&mut ps, &mut session, &mut glue, 500);
    assert!(matches!(again, UriPumpOutcome::Ended), "the handoff fired exactly once");
}

/// A sidecar pick replaced by a PGS pick installs in place the same way (the
/// sidecar selection is dropped by the pick path; the worker result installs
/// on a later pump frame, no stop sent).
#[test]
fn sidecar_to_pgs_hot_switch_installs_in_place() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::commit_subtitle_selection(&mut ps, -1, 9, false);
    super::sidecar::select_without_fetch_for_test(9);
    assert!(crate::route::subtitle_is_sidecar(&ps), "premise: a sidecar is picked");
    // The PGS pick: commit (embedded), facts ride in, sidecar deselected.
    crate::route::commit_subtitle_selection(&mut ps, 1, 5, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "pgs");
    super::sidecar::deselect();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(synthetic_pgs())),
        || true,
    );
    assert!(pump_until_pgs_installed(&mut ps, &mut session, &mut glue, &pgs_id(4, 5), 101));
    assert_eq!(super::sidecar::selected_stream_id(), None, "the sidecar selection is gone");
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was ever sent"
    );
}

/// Lifecycle holes, closed: a URI start that fails AFTER prepare installed
/// the PGS source frees it; `reset_subtitle` and `reset_session` free it; and
/// the installed-for guard is the full identity — another item reusing the
/// sid is not the installed track.
#[test]
fn failed_start_and_session_resets_stop_the_pgs_source() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let install = |ps: &crate::route::PlaybackSession| {
        assert_eq!(
            super::uri_route::prepare_uri_subtitles_seamed(
                ps,
                recording_fetch(Rc::new(RefCell::new(Vec::new())), Some(synthetic_pgs())),
                || true,
            ),
            Ok(())
        );
        assert!(super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "premise: installed");
    };

    let ps = embedded_sub_session(5, "pgs");
    install(&ps);
    let other_item = super::uri::pgs::SourceIdentity {
        item: "ffffffffffffffffffffffffffffffff".into(),
        ..pgs_id(5, 6)
    };
    assert!(
        !super::uri::pgs::is_installed_for(&other_item),
        "a new item reusing the sid is not the installed source"
    );

    // start_uri_inner fails (no URL on this session): the source frees.
    let mut pa = PlayerAdapter::new(mt());
    let ticket = crate::route::begin_route_start().expect("mint a start transaction");
    assert!(crate::route::prepare_route_start(ticket));
    let mut bare = crate::route::PlaybackSession::default();
    let started = super::uri_route::start_uri_inner(&mut bare, &mut pa, ticket);
    assert!(started.is_err(), "no URL: the start refuses");
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "the failed start freed the source");

    install(&ps);
    super::reset_subtitle();
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "reset_subtitle freed the source");

    install(&ps);
    SHARED.reset_session();
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "reset_session freed the source");
}

/// Off frees the PGS source (through the pump's hot-switch check, the path a
/// live Off pick takes), and URI teardown frees it too (`take_reporter` is
/// the unconditional teardown call): the 27 MB raw stream and its decoder
/// never outlive the pick or the play.
#[test]
fn pgs_source_stops_on_off_and_on_teardown() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    super::uri::pgs::stop();
    let ps = embedded_sub_session(5, "pgs"); // sid 6
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_seamed(
            &ps,
            recording_fetch(Rc::new(RefCell::new(Vec::new())), Some(synthetic_pgs())),
            || true,
        ),
        Ok(())
    );
    assert!(super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "premise: installed before play");

    // Off mid-play: commit the Off pick, then one pump frame.
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::commit_subtitle_selection(&mut ps, -1, 0, true);
    assert_eq!(crate::route::cur_sub_sid(&ps), 0, "premise: the pick is Off");
    let outcome = pump(&mut ps, &mut session, &mut glue, 100);
    assert!(matches!(outcome, UriPumpOutcome::Live), "Off never disturbs the play");
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "Off freed the overlay source");

    // Teardown: reinstall, then the teardown's reporter take frees it.
    let ps = embedded_sub_session(5, "pgs");
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_seamed(
            &ps,
            recording_fetch(Rc::new(RefCell::new(Vec::new())), Some(synthetic_pgs())),
            || true,
        ),
        Ok(())
    );
    assert!(super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "premise: reinstalled");
    let mut glue = UriGlue::default();
    let _ = super::uri_route::take_reporter(&mut glue);
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "teardown freed the overlay source");
    super::sidecar::reset();
}


/// A fetch that parks until released (bounded by its own 10 s failsafe so a
/// broken test can never hang the suite), recording its key on entry.
fn gated_fetch(
    release: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<(String, String)>>>,
    body: Vec<u8>,
) -> impl Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync + 'static {
    move |key: &str, codec: &str| {
        calls.lock().unwrap().push((key.to_string(), codec.to_string()));
        let start = std::time::Instant::now();
        while !release.load(Relaxed) && start.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Some(body.clone())
    }
}

/// Pre-play PGS is async like the hot switch: prepare returns with the fetch
/// in flight (no frame-thread wait on a whole-film download), the pump
/// installs when the worker lands — and an Off during the flight cancels it
/// so the late result can never install.
#[test]
fn preplay_pgs_fetch_installs_from_the_worker_and_off_cancels_it() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();

    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 6, 5, "pgs");
    let calls = Arc::new(Mutex::new(Vec::new()));
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            recording_fetch_arc(calls.clone(), Some(synthetic_pgs())),
            || true,
        ),
        Ok(()),
        "pre-play starts the worker and returns without waiting on it"
    );
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "nothing installs on the prepare frame");
    assert!(super::uri::pgs::has_pending(), "the fetch is in flight");
    assert!(pump_until_pgs_installed(&mut ps, &mut session, &mut glue, &pgs_id(5, 6), 100));
    assert_eq!(calls.lock().unwrap().len(), 1, "the stream was fetched exactly once");
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");

    // Off during the flight: the result is discarded, never installed.
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 6, 5, "pgs");
    let release = Arc::new(AtomicBool::new(false));
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), synthetic_pgs()),
            || true,
        ),
        Ok(())
    );
    assert!(super::uri::pgs::has_pending(), "premise: the gated fetch is in flight");
    crate::route::commit_subtitle_selection(&mut ps, -1, 0, true);
    let outcome = pump(&mut ps, &mut session, &mut glue, 200);
    assert!(matches!(outcome, UriPumpOutcome::Live), "Off during the flight keeps the play");
    assert!(!super::uri::pgs::has_pending(), "Off cancelled the flight");
    release.store(true, Relaxed);
    for now in 201..215_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)), "the late result never installs");
    assert_eq!(session.state(), SessionState::Playing);
}

/// A failing pre-play PGS worker declines into the one handoff from the pump
/// (the async counterpart of the synchronous prepare decline).
#[test]
fn preplay_pgs_fetch_failure_hands_off_once() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 6, 5, "pgs");
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), None),
            || true,
        ),
        Ok(()),
        "the failure surfaces from the worker, not at prepare"
    );
    let mut outcome = pump(&mut ps, &mut session, &mut glue, 100);
    for step in 0..300_u64 {
        if matches!(outcome, UriPumpOutcome::HandedOff { .. }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        outcome = pump(&mut ps, &mut session, &mut glue, 101 + step);
    }
    match outcome {
        UriPumpOutcome::HandedOff { reason, .. } => {
            assert_eq!(reason, RuntimeReason::SubtitleUnobtainable);
        }
        _ => panic!("a failed pre-play PGS fetch hands off, once"),
    }
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(5, 6)));
    let again = pump(&mut ps, &mut session, &mut glue, 500);
    assert!(matches!(again, UriPumpOutcome::Ended), "the handoff fired exactly once");
}

/// A newer PGS pick supersedes a gated worker still in flight: only the
/// newest fetch can ever install (single pending slot), and the superseded
/// worker's late result is discarded even after it completes.
#[test]
fn superseded_pgs_worker_never_installs() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    crate::route::commit_subtitle_selection(&mut ps, 1, 5, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "pgs");
    super::sidecar::deselect();
    let release = Arc::new(AtomicBool::new(false));
    let gated_calls = Arc::new(Mutex::new(Vec::new()));
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        gated_fetch(release.clone(), gated_calls.clone(), synthetic_pgs()),
        || true,
    );
    assert!(super::uri::pgs::has_pending(), "premise: B's fetch is gated in flight");

    // Pick C while B is still flying: B's slot is superseded by C's worker.
    crate::route::commit_subtitle_selection(&mut ps, 2, 7, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 7, 6, "pgs");
    super::sidecar::deselect();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        101,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(synthetic_pgs())),
        || true,
    );
    release.store(true, Relaxed);
    assert!(pump_until_pgs_installed(&mut ps, &mut session, &mut glue, &pgs_id(6, 7), 102));
    for now in 400..420_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert!(super::uri::pgs::is_installed_for(&pgs_id(6, 7)), "C installed");
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(4, 5)), "B never installed");
    assert_eq!(gated_calls.lock().unwrap().len(), 1, "B's worker ran (and was discarded)");
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
}


/// Pre-play embedded TEXT defers its transport to the pump: prepare returns
/// `Ok` having started nothing (the native-vs-fetch decision needs
/// `sourceInfo` first), pump frames run freely meanwhile, and only once the
/// pipeline answers with no exposed text track does the pump start the
/// gated worker fetch — whose decoded file it then installs when released.
/// Covered for SRT (converted) and ASS (retained authored).
#[test]
fn preplay_text_fetch_installs_from_the_worker() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();

    // SRT: sid 5, stream index 4.
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    let release = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nAsync preplay cue\n";
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            gated_fetch(release.clone(), calls.clone(), srt.to_vec()),
            || true,
        ),
        Ok(()),
        "pre-play defers the text transport and returns without waiting on it"
    );
    assert!(
        !super::uri::text_fetch::has_pending(),
        "no worker starts at prepare: the decision waits for sourceInfo"
    );
    assert_eq!(
        super::sidecar::selected_stream_id(),
        None,
        "nothing installs on the prepare frame"
    );
    // Pump frames complete while undecided — the frame thread is never
    // parked in an HTTP fetch, and no fetch is started on a guess.
    for now in 100..110_u64 {
        let outcome = pump(&mut ps, &mut session, &mut glue, now);
        assert!(matches!(outcome, UriPumpOutcome::Live), "frames run during the flight");
    }
    assert!(!super::uri::text_fetch::has_pending(), "still undecided: no fetch started");
    assert!(calls.lock().unwrap().is_empty(), "Jellyfin was not asked yet");
    // `sourceInfo` answers with no exposed text tracks: the pump's decision
    // starts the fallback worker fetch (gated) exactly once.
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        150,
        gated_fetch(release.clone(), calls.clone(), srt.to_vec()),
    );
    assert!(super::uri::text_fetch::has_pending(), "the fallback fetch is in flight");
    for _ in 0..300_u64 {
        if !calls.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/4/0/Stream.srt"), "srt".to_string())],
        "the planned .srt key was asked exactly once, on the worker"
    );
    assert!(super::uri::text_fetch::has_pending(), "still gated in flight");
    release.store(true, Relaxed);
    assert!(
        pump_until_text_installed(&mut ps, &mut session, &mut glue, 5, 200),
        "the worker result installs on a later pump frame"
    );
    assert!(installed_sidecar_script().contains("Async preplay cue"));
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was ever sent"
    );
    super::sidecar::reset();

    // ASS: sid 3, stream index 2 — asked as .ass and retained authored.
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 3, 2, "ass");
    let release = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let ass = b"[Script Info]\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\pos(300,100)}Signed async\n";
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            gated_fetch(release.clone(), calls.clone(), ass.to_vec()),
            || true,
        ),
        Ok(())
    );
    assert!(
        !super::uri::text_fetch::has_pending(),
        "the ASS transport is deferred like the SRT one"
    );
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        150,
        gated_fetch(release.clone(), calls.clone(), ass.to_vec()),
    );
    assert!(super::uri::text_fetch::has_pending(), "the ASS fetch is in flight");
    assert_ne!(super::sidecar::selected_stream_id(), Some(3), "nothing installed yet");
    release.store(true, Relaxed);
    assert!(pump_until_text_installed(&mut ps, &mut session, &mut glue, 3, 200));
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(format!("/Videos/{SUB_ITEM}/{SUB_SOURCE}/Subtitles/2/0/Stream.ass"), "ass".to_string())]
    );
    assert!(
        installed_sidecar_script().contains("{\\pos(300,100)}Signed async"),
        "authored ASS kept whole"
    );
    super::sidecar::reset();
}

/// A failing pre-play TEXT worker declines from the pump into the one
/// handoff at the current (confirmed) position — one log line, once.
#[test]
fn preplay_text_fetch_failure_hands_off_once_at_the_current_position() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let before = eventlog_len();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), None),
            || true,
        ),
        Ok(()),
        "prepare starts nothing for a text plan"
    );
    assert!(!super::uri::text_fetch::has_pending(), "the decision is deferred to the pump");
    // The pipeline exposes no text track: the pump starts the (failing)
    // fallback fetch, whose failure surfaces from the worker, not at prepare.
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), None),
    );
    let mut outcome = pump(&mut ps, &mut session, &mut glue, 110);
    for step in 0..300_u64 {
        if matches!(outcome, UriPumpOutcome::HandedOff { .. }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        outcome = pump(&mut ps, &mut session, &mut glue, 101 + step);
    }
    match outcome {
        UriPumpOutcome::HandedOff { position_ms, reason } => {
            assert_eq!(reason, RuntimeReason::SubtitleUnobtainable);
            assert_eq!(
                position_ms,
                Some(5_000 - super::uri::session::PREPARE_FEED_BACKOFF_MS),
                "handed off at the position where the failure landed, not at 0"
            );
        }
        _ => panic!("a failed pre-play text fetch hands off, once"),
    }
    assert!(!super::uri::text_fetch::has_pending());
    assert_ne!(super::sidecar::selected_stream_id(), Some(5), "nothing installed on failure");
    let again = pump(&mut ps, &mut session, &mut glue, 500);
    assert!(matches!(again, UriPumpOutcome::Ended), "the handoff fired exactly once");
    let tail = eventlog_tail_from(before);
    assert_eq!(
        tail.matches("selected subtitle fetch failed").count(),
        1,
        "exactly one decline line for the one failure:\n{tail}"
    );
}

/// Every abandonment of the pick cancels a gated fallback text fetch
/// (started by the pump's decision once `sourceInfo` exposed no native
/// track), and its late result never installs: Off mid-flight (through the
/// pump), a failed URI start, URI teardown (`take_reporter`),
/// `reset_subtitle` and `reset_session`.
#[test]
fn preplay_text_pending_cancelled_by_off_failed_start_teardown_and_resets() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nNever installed\n".to_vec();

    // Off during the flight.
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    let release = Arc::new(AtomicBool::new(false));
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), srt.clone()),
            || true,
        ),
        Ok(())
    );
    assert!(
        !super::uri::text_fetch::has_pending(),
        "premise: prepare deferred the transport to the pump"
    );
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        150,
        gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), srt.clone()),
    );
    assert!(super::uri::text_fetch::has_pending(), "premise: gated fallback flight in flight");
    crate::route::commit_subtitle_selection(&mut ps, -1, 0, true);
    let outcome = pump(&mut ps, &mut session, &mut glue, 200);
    assert!(matches!(outcome, UriPumpOutcome::Live), "Off during the flight keeps the play");
    assert!(!super::uri::text_fetch::has_pending(), "Off cancelled the flight");
    release.store(true, Relaxed);
    for now in 201..215_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert_ne!(super::sidecar::selected_stream_id(), Some(5), "the late result never installs");
    assert_eq!(session.state(), SessionState::Playing);

    // A failed start after the fallback flight began frees the flight.
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt"); // sid 5
    let release = Arc::new(AtomicBool::new(false));
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        150,
        gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), srt.clone()),
    );
    assert!(super::uri::text_fetch::has_pending(), "premise: fetch in flight");
    let mut pa = PlayerAdapter::new(mt());
    let ticket = crate::route::begin_route_start().expect("mint a start transaction");
    assert!(crate::route::prepare_route_start(ticket));
    let mut bare = crate::route::PlaybackSession::default();
    assert!(super::uri_route::start_uri_inner(&mut bare, &mut pa, ticket).is_err(), "no URL: the start refuses");
    assert!(!super::uri::text_fetch::has_pending(), "the failed start freed the flight");
    release.store(true, Relaxed);

    // reset_subtitle frees the flight.
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    let release = Arc::new(AtomicBool::new(false));
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        150,
        gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), srt.clone()),
    );
    assert!(super::uri::text_fetch::has_pending(), "premise: fetch in flight");
    super::reset_subtitle();
    assert!(!super::uri::text_fetch::has_pending(), "reset_subtitle freed the flight");
    release.store(true, Relaxed);

    // reset_session frees the flight.
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    let release = Arc::new(AtomicBool::new(false));
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        150,
        gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), srt.clone()),
    );
    assert!(super::uri::text_fetch::has_pending(), "premise: fetch in flight");
    SHARED.reset_session();
    assert!(!super::uri::text_fetch::has_pending(), "reset_session freed the flight");
    release.store(true, Relaxed);

    // Teardown frees the flight.
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    let release = Arc::new(AtomicBool::new(false));
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        150,
        gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), srt),
    );
    assert!(super::uri::text_fetch::has_pending(), "premise: fetch in flight");
    let _ = super::uri_route::take_reporter(&mut glue);
    assert!(!super::uri::text_fetch::has_pending(), "teardown freed the flight");
    release.store(true, Relaxed);
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_ne!(super::sidecar::selected_stream_id(), Some(5), "the late result never installs");
    super::sidecar::reset();
}

/// A TEXT hot switch never fetches on the pump frame and never re-fetches
/// per frame while pending: the starting frame installs nothing and stops
/// nothing, frames run freely during the flight, and the worker's result
/// installs in place when it lands.
#[test]
fn text_hot_switch_is_async_and_never_refetches_while_pending() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    hot_switch_to_embedded_b(&mut ps, true);

    let release = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let b_srt = b"1\n00:00:01,000 --> 00:00:03,000\nBravo async switch\n".to_vec();
    queue_empty_source_info(&mut session, 99);
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        gated_fetch(release.clone(), calls.clone(), b_srt),
        || true,
    );
    assert!(super::uri::text_fetch::has_pending(), "the fetch is in flight");
    assert_ne!(
        super::sidecar::selected_stream_id(),
        Some(5),
        "the starting frame installs nothing itself"
    );
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was sent for a text hot switch"
    );
    for _ in 0..300_u64 {
        if !calls.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(calls.lock().unwrap().len(), 1, "premise: B's worker entered its fetch");
    for now in 101..111_u64 {
        let outcome = pump(&mut ps, &mut session, &mut glue, now);
        assert!(matches!(outcome, UriPumpOutcome::Live), "frames run during the flight");
    }
    assert_eq!(
        calls.lock().unwrap().len(),
        1,
        "no re-fetch per frame while the pick's fetch is pending"
    );
    assert!(super::uri::text_fetch::has_pending(), "still gated in flight");
    release.store(true, Relaxed);
    assert!(
        pump_until_text_installed(&mut ps, &mut session, &mut glue, 5, 200),
        "the worker result installs on a later pump frame"
    );
    assert_eq!(calls.lock().unwrap().len(), 1, "B fetched exactly once");
    let script = installed_sidecar_script();
    assert!(script.contains("Bravo async switch"), "B's cues reached the renderer: {script}");
    assert!(!script.contains("Alpha first"), "A is gone, not layered under B: {script}");
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was ever sent"
    );
    super::sidecar::reset();
}

/// Two text picks in quick succession: only the newest fetch can install
/// (single pending slot); the superseded worker's late result is discarded
/// even after it completes.
#[test]
fn superseded_text_worker_never_installs() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    hot_switch_to_embedded_b(&mut ps, true); // B: sid 5, index 4

    let release = Arc::new(AtomicBool::new(false));
    let gated_calls = Arc::new(Mutex::new(Vec::new()));
    let b_srt = b"1\n00:00:01,000 --> 00:00:03,000\nBravo superseded\n".to_vec();
    queue_empty_source_info(&mut session, 99);
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        gated_fetch(release.clone(), gated_calls.clone(), b_srt),
        || true,
    );
    assert!(super::uri::text_fetch::has_pending(), "premise: B's fetch is gated in flight");

    // Pick C while B is still flying: B's slot is superseded by C's worker.
    crate::route::commit_subtitle_selection(&mut ps, 2, 7, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 7, 6, "srt");
    super::sidecar::deselect();
    let c_calls = Arc::new(Mutex::new(Vec::new()));
    let c_srt = b"1\n00:00:01,000 --> 00:00:03,000\nCharlie wins\n".to_vec();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        101,
        recording_fetch_arc(c_calls.clone(), Some(c_srt)),
        || true,
    );
    release.store(true, Relaxed);
    assert!(
        pump_until_text_installed(&mut ps, &mut session, &mut glue, 7, 102),
        "C installs from its worker"
    );
    for now in 400..420_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert_eq!(super::sidecar::selected_stream_id(), Some(7), "C is the installed selection");
    let script = installed_sidecar_script();
    assert!(script.contains("Charlie wins"), "C's cues reached the renderer: {script}");
    assert!(!script.contains("Bravo superseded"), "B never installed: {script}");
    assert_eq!(gated_calls.lock().unwrap().len(), 1, "B's worker ran (and was discarded)");
    assert_eq!(c_calls.lock().unwrap().len(), 1, "C fetched exactly once");
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was ever sent"
    );
    super::sidecar::reset();
}

/// A sidecar pick made while an embedded TEXT fetch is in flight cancels
/// that flight and its late result never installs over the sidecar — even
/// when the carried embedded facts for the same sid survive the commit
/// (same-sid re-commit keeps them), so only the explicit sidecar check in
/// `current_text_identity` keeps the poll from matching them. Regression
/// test for review #57 §2.1.
#[test]
fn sidecar_pick_during_text_flight_never_installs_the_text() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    let release = Arc::new(AtomicBool::new(false));
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nEmbedded never installed\n".to_vec();
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), srt.clone()),
            || true,
        ),
        Ok(())
    );
    assert!(
        !super::uri::text_fetch::has_pending(),
        "premise: prepare deferred the transport to the pump"
    );
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        150,
        gated_fetch(release.clone(), Arc::new(Mutex::new(Vec::new())), srt),
    );
    assert!(super::uri::text_fetch::has_pending(), "premise: gated text fetch in flight");

    // The viewer picks the sidecar for the SAME stream id: the commit marks
    // the pick a sidecar but keeps the carried facts (same sid), and the
    // renderer's selection is the sidecar's (test selection, no file).
    crate::route::commit_subtitle_selection(&mut ps, -1, 5, false);
    assert!(crate::route::subtitle_is_sidecar(&ps), "premise: the pick is a sidecar");
    assert!(
        crate::route::cur_sub(&ps).is_some(),
        "premise: same-sid commit kept the carried embedded facts"
    );
    super::sidecar::select_without_fetch_for_test(5);

    release.store(true, Relaxed);
    let outcome = pump(&mut ps, &mut session, &mut glue, 200);
    assert!(matches!(outcome, UriPumpOutcome::Live), "a sidecar pick never disturbs the play");
    for now in 201..215_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert!(!super::uri::text_fetch::has_pending(), "the sidecar pick cancelled the flight");
    assert!(
        super::sidecar::ass_source(false).is_none(),
        "the embedded text result never installed over the sidecar pick"
    );
    assert_eq!(session.state(), SessionState::Playing);
    super::sidecar::reset();
}

/// A pre-play text fetch whose body does not DECODE (a server error page in
/// subtitle clothing) fails on the worker exactly like a fetch failure:
/// `decode_fetched -> None -> Failed`, one handoff at the confirmed
/// position. (Review #57 §4.2: the decode half of the worker was untested.)
#[test]
fn preplay_text_decode_failure_hands_off_once() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "srt");
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            recording_fetch_arc(
                Arc::new(Mutex::new(Vec::new())),
                Some(b"<html><body>not a subtitle</body></html>".to_vec()),
            ),
            || true,
        ),
        Ok(()),
        "the decode failure surfaces from the worker, not at prepare"
    );
    assert!(!super::uri::text_fetch::has_pending(), "prepare deferred the transport");
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(
            Arc::new(Mutex::new(Vec::new())),
            Some(b"<html><body>not a subtitle</body></html>".to_vec()),
        ),
    );
    let mut outcome = pump(&mut ps, &mut session, &mut glue, 110);
    for step in 0..300_u64 {
        if matches!(outcome, UriPumpOutcome::HandedOff { .. }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
        outcome = pump(&mut ps, &mut session, &mut glue, 101 + step);
    }
    match outcome {
        UriPumpOutcome::HandedOff { position_ms, reason } => {
            assert_eq!(reason, RuntimeReason::SubtitleUnobtainable);
            assert_eq!(
                position_ms,
                Some(5_000 - super::uri::session::PREPARE_FEED_BACKOFF_MS),
                "handed off at the confirmed position, not at 0"
            );
        }
        _ => panic!("a decode-failed pre-play text fetch hands off, once"),
    }
    assert!(super::sidecar::ass_source(false).is_none(), "no partial install survives");
    assert_ne!(super::sidecar::selected_stream_id(), Some(5));
    let again = pump(&mut ps, &mut session, &mut glue, 500);
    assert!(matches!(again, UriPumpOutcome::Ended), "the handoff fired exactly once");
    super::sidecar::reset();
}

/// Cross-type pending: a PGS pick made while a TEXT fetch is still gated in
/// flight supersedes it — the text result never installs (its poll sees no
/// text identity for a bitmap plan) and the PGS pick installs in place.
/// (Review #57 §4.2.)
#[test]
fn pgs_pick_supersedes_a_pending_text_fetch() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = uri_play_with_embedded_a_installed();
    hot_switch_to_embedded_b(&mut ps, true);

    let release = Arc::new(AtomicBool::new(false));
    let gated_calls = Arc::new(Mutex::new(Vec::new()));
    let b_srt = b"1\n00:00:01,000 --> 00:00:03,000\nBravo superseded by PGS\n".to_vec();
    queue_empty_source_info(&mut session, 99);
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        gated_fetch(release.clone(), gated_calls.clone(), b_srt),
        || true,
    );
    assert!(super::uri::text_fetch::has_pending(), "premise: gated text fetch in flight");

    // Pick the same row as a PGS track while the text fetch is still flying.
    crate::route::commit_subtitle_selection(&mut ps, 1, 5, true);
    crate::route::set_carried_subtitle_for_test(&mut ps, 5, 4, "pgs");
    super::sidecar::deselect();
    let pgs_calls = Arc::new(Mutex::new(Vec::new()));
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        101,
        recording_fetch_arc(pgs_calls.clone(), Some(synthetic_pgs())),
        || true,
    );
    assert!(!super::uri::text_fetch::has_pending(), "the PGS pick superseded the text flight");

    release.store(true, Relaxed);
    assert!(
        pump_until_pgs_installed(&mut ps, &mut session, &mut glue, &pgs_id(4, 5), 102),
        "the PGS pick installs from its worker"
    );
    for now in 400..420_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert!(super::uri::pgs::is_installed_for(&pgs_id(4, 5)), "PGS installed");
    assert_eq!(super::sidecar::selected_stream_id(), None, "no text source shadows the PGS pick");
    assert!(super::sidecar::ass_source(false).is_none(), "the superseded text never installed");
    assert_eq!(gated_calls.lock().unwrap().len(), 1, "the text worker ran (and was discarded)");
    assert_eq!(pgs_calls.lock().unwrap().len(), 1, "the PGS stream fetched exactly once");
    assert_eq!(session.state(), SessionState::Playing, "the play never stopped");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no stop was ever sent"
    );
}

/// The URI seek landing commits the route's user-seek epoch (F7): afterwards
/// there is nothing left for a post-handoff claim to adopt as a stale target.
#[test]
fn uri_seek_landing_commits_the_user_seek() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::player::request_seek(30_000_000_000);
    pump(&mut ps, &mut session, &mut glue, 100);
    assert_eq!(session.state(), SessionState::Seeking, "premise: seek in flight");
    let seek = session.client_mut().transport().request_of("seek");
    session
        .client_mut()
        .transport()
        .queue(seek, "seek", r#"{"returnValue":true,"mediaId":"m1"}"#);
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":29500}"#);
    pump(&mut ps, &mut session, &mut glue, 101);
    assert_eq!(session.state(), SessionState::Playing, "seek landed");
    assert!(
        !crate::route::commit_user_seek(),
        "the landing already committed the seek: no stale pending target remains"
    );
}

/// Plan v6 E1: the opaque-surface bit follows the URI window — off before it
/// exists, on once created, off again after the release.
#[test]
fn uri_window_publishes_the_opaque_surface_bit() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut session = begun(90_000_000_000, None);
    assert!(!surface_bound(&session), "no window yet: surface stays opaque");
    let token = mt();
    let _ = session.poll(10, &token);
    assert!(session.window_live());
    assert!(surface_bound(&session), "window live: the bit publishes");
    session.stop(20);
    assert!(poll_uri_release(&mut session, &token, 21));
    assert!(!surface_bound(&session), "released: the bit clears");
}

/// Defect C: while a URI release is PARKED the live slot is empty but the
/// exported window is still live (until the settle destroys it), so the
/// engine projection must keep answering `Uri` and the surface bit must stay
/// bound — answering `None`/false for the empty slot took the badge away and
/// covered a still-playing picture with the opaque app surface. Both truths
/// return only at the settle. The delayed-release window truth is driven on
/// the fake (the adapter's production transport cannot create a window on a
/// host), through the same generic projections the adapter calls; the
/// adapter half pins `which()` over its own parked slot.
#[test]
fn parking_keeps_the_engine_and_surface_truthful() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    // Fake half: a stop whose release is delayed — the parked state.
    let mut session = UriSession::new(
        FakeMedia {
            release_after_polls: 3,
            ..FakeMedia::default()
        },
        FakeWindow::default(),
    );
    session.begin(
        "http://tv.local:8096/Videos/x/stream.mkv?static=true&ApiKey=t".into(),
        "app",
        None,
        None,
        90_000_000_000,
        "mkv",
        "hevc",
        2,
        0,
        None,
        0,
    );
    let token = mt();
    let _ = session.poll(10, &token);
    assert!(session.window_live(), "premise: window bound before the stop");
    let load = session.client_mut().transport().request_of("load");
    session
        .client_mut()
        .transport()
        .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
    let _ = session.poll(11, &token);
    session.stop(20);
    assert!(
        !poll_uri_release(&mut session, &token, 21),
        "premise: the release is still owed — this session is parked"
    );
    assert_eq!(
        parked_which(Some(&session)),
        Some(super::uri_route::Which::Uri),
        "parked: the engine projection stays Uri"
    );
    assert!(
        uri_surface_bound(None, Some(&session)),
        "parked: the window is still live, so the surface stays bound"
    );
    assert!(surface_bound(&session), "the parked session's own window bit");

    // The settle: only now do both projections go away (the window is
    // destroyed inside it, and the parked session is taken after it).
    let mut done = false;
    for now in 22..40 {
        if poll_uri_release(&mut session, &token, now) {
            done = true;
            break;
        }
    }
    assert!(done, "the delayed release settles on a later poll");
    assert!(!session.window_live(), "the settle destroyed the window");
    assert_eq!(parked_which(None::<&TestSession>), None, "settle taken: no engine");
    assert!(
        !uri_surface_bound(None::<&TestSession>, None::<&TestSession>),
        "settle taken: the surface bit clears with the window"
    );

    // Adapter half: `pa.which()` over the adapter's own parked slot. The host
    // transport releases at once, so the parked state is installed directly
    // (the projection under test does not care how the session got parked).
    let mut pa = PlayerAdapter::new(mt());
    assert_eq!(pa.which(), None, "empty slot, nothing parked");
    let mut prod: UriPlayback = UriSession::new(
        nj_platform::tv::uri::DefaultTransport::default(),
        SinkExportedWindow::new(),
    );
    prod.begin(
        "http://tv.local:8096/Videos/x/stream.mkv".into(),
        "app",
        None,
        None,
        90_000_000_000,
        "mkv",
        "hevc",
        0,
        0,
        None,
        uri_now_ms(),
    );
    prod.stop(uri_now_ms());
    pa.park_uri_release(prod);
    assert!(pa.has_pending_uri_release(), "premise: a release is parked");
    assert_eq!(
        pa.which(),
        Some(super::uri_route::Which::Uri),
        "parked: the badge stays TV while the release is owed"
    );
    assert!(
        pa.poll_pending_uri_release_once(uri_now_ms()),
        "the host transport's release settles in one poll"
    );
    let _ = pa.take_pending_uri_release();
    assert_eq!(pa.which(), None, "settle taken: the badge goes absent with the window");
    assert!(!pa.uri_surface_bound(), "settle taken: no URI window bounds the surface");
}

/// The conformance scenario (plan v5 D8): start → seek → track change → end of
/// stream → stop, executed against the URI engine here and the feed engine below
/// (hostsim), asserting the same shared facts on both.
#[test]
fn start_seek_track_end_stop_runs_on_both_engines() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    uri_conformance_half();
    #[cfg(feature = "hostsim")]
    feed_conformance_half();
}

fn uri_conformance_half() {
    let log = new_log();
    let mut ps = crate::route::PlaybackSession::default();
    let mut session = begun(90_000_000_000, Some(log.clone()));
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    let load = session.client_mut().transport().request_of("load");
    session
        .client_mut()
        .transport()
        .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
    pump(&mut ps, &mut session, &mut glue, 11);
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":1,"codec":"DTS","channels":6,"language":"en","pid":257},{"index":0,"codec":"AAC","channels":2,"language":"en","pid":258}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AAC","channels":2},{"index":1,"codec":"DTS","channels":6}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 12);
    pump(&mut ps, &mut session, &mut glue, 13);
    let play = session.client_mut().transport().request_of("play");
    session
        .client_mut()
        .transport()
        .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 20);
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"videoInfo":{"width":1920,"height":1080},"currentTime":5000,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 21);
    assert_eq!(session.state(), SessionState::Playing, "start");
    assert!(SHARED.seen_frame.load(Relaxed));

    // Seek: the mailbox is consumed by the pump; landing is seekDone + sample.
    crate::player::request_seek(30_000_000_000);
    pump(&mut ps, &mut session, &mut glue, 100);
    assert_eq!(session.state(), SessionState::Seeking);
    let seek = session.client_mut().transport().request_of("seek");
    session
        .client_mut()
        .transport()
        .queue(seek, "seek", r#"{"returnValue":true,"mediaId":"m1"}"#);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"seekDone":{"mediaId":"m1"},"currentTime":29500}"#);
    pump(&mut ps, &mut session, &mut glue, 101);
    assert_eq!(session.state(), SessionState::Playing, "seek landed");
    assert_eq!(session.clock().confirmed_ms(), Some(29_500));
    assert!(!SHARED.seeking.load(Relaxed));

    // Track: container 0 (DTS) is service 1 here (sourceInfo scripted in file
    // order with service indexes, as in the audio-switch test); verified
    // before it counts.
    // (selected_audio already holds the service-selected track 0 from audioInfo
    // — see audio_switch_waits_for_audioinfo_agreement — and must stay there
    // until the select agrees.)
    switch_audio_uri(&ps, &mut session, 0, 200).expect("map is forced");
    assert_eq!(session.selected_audio(), Some(0), "sent, not yet landed");
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 201);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 202);
    assert_eq!(session.selected_audio(), Some(1), "track change verified");

    // End: EndOfStream with a known duration sets the shared ended fact.
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"endOfStream":true}"#);
    let outcome = pump(&mut ps, &mut session, &mut glue, 300);
    assert!(matches!(outcome, UriPumpOutcome::Ended));
    assert!(SHARED.ended.load(Relaxed), "ended requires (and here has) a duration");

    // Stop: the session is already released by the end settle; a stop after it is
    // a no-op that still leaves nothing alive.
    let token = mt();
    session.stop(400);
    assert!(poll_uri_release(&mut session, &token, 401));
    assert!(!session.window_live());
}

#[cfg(feature = "hostsim")]
fn feed_conformance_half() {
    use std::os::raw::c_int;
    reset_shared();
    crate::player::ffi_host::reset_native_lifecycle_for_test();
    crate::player::ffi_host::force_clocksink_for_test(true);
    crate::player::ffi_host::force_object_ready_for_test(true);
    crate::player::ffi_host::reset_seek_probe_for_test(None);
    crate::player::set_native_seek_refused(false);
    let mut pa = PlayerAdapter::new(mt());
    let epoch = SHARED.begin_native_session().expect("native session");
    let mut eng = super::engine::streaming_engine_for_test(epoch);
    eng.stage = super::shared::Stage::Playing;
    pa.install(eng);
    assert_eq!(pa.which(), Some(super::uri_route::Which::Feed), "start: feed arm");
    SHARED.duration_ns.store(7_200_000_000_000, Relaxed);
    SHARED.file_size.store(50_000_000_000, Relaxed); // the seek branch's direct-play gate
    SHARED.playpos_ns.store(60_000_000_000, Relaxed);
    crate::player::set_seek_mode(super::SeekMode::NativeSeek);
    let mut ps = crate::route::PlaybackSession::default();
    let mut now: u32 = 1_000;
    let frame = |ps: &mut crate::route::PlaybackSession, pa: &mut PlayerAdapter, now: &mut u32| {
        let _scope = nj_base::task::FrameScope::enter();
        *now += 16;
        super::pump::pump(ps, pa, *now);
    };

    // Seek: armed by the pump, landed by the keyframe + clocksink (no reload).
    super::engine::RELOAD_AT_LOG.lock().unwrap_or_else(|e| e.into_inner()).clear();
    crate::player::request_seek(905_000_000_000);
    for _ in 0..20 {
        frame(&mut ps, &mut pa, &mut now);
        if pa.engine().is_some_and(|e| e.flushed) {
            break;
        }
    }
    assert!(pa.engine().is_some_and(|e| e.flushed), "the pump armed the seek");
    {
        SHARED.seek_to_ns.store(-1, std::sync::atomic::Ordering::Release);
        // Enough of BOTH lanes to prime: `seeking` clears only on the prime's Play, which
        // needs video past PRIME_NS and audio past PRIME_AUDIO_NS — or the video-only
        // escape at PRIME_VIDEO_MAX_NS. Sixty video AUs span 2.46 s, short of that escape,
        // and with no audio lane nothing primes; the pump rig's 60-AU landing never
        // asserts `seeking` for exactly this reason. The audio top-up mirrors
        // `segment_seek_played` there, and the wider video span clears the escape either way.
        let au = [0u8; 64];
        let qv = &mut **pa.engine().unwrap().aq_video.as_mut().unwrap() as *mut crate::aq::AuQueue;
        for i in 0..100 {
            let key = if i == 0 { crate::aq::AU_KEY } else { 0 };
            crate::aq::aq_push(qv, au.as_ptr(), au.len() as c_int, 905_000_000_000 + i * 41_708_333, key, 1);
        }
        let qa = &mut **pa.engine().unwrap().aq_audio.as_mut().unwrap() as *mut crate::aq::AuQueue;
        for i in 0..100 {
            crate::aq::aq_push(qa, au.as_ptr(), au.len() as c_int, 905_000_000_000 + i * 32_000_000, 1, 2);
        }
    }
    for _ in 0..300 {
        frame(&mut ps, &mut pa, &mut now);
        if !SHARED.seeking.load(Relaxed) {
            break;
        }
    }
    assert!(!SHARED.seeking.load(Relaxed), "seek landed");
    assert_eq!(crate::player::ffi_host::seek_log_for_test(), vec![905_000], "the sink seek, once");
    assert!(super::engine::RELOAD_AT_LOG.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

    // Track: on the feed a native switch is a reload at the current position; the
    // rig has no route URL, so it settles NoRoute and the engine is unchanged —
    // the stage-then-settle shape the URI arm mirrors without the reload.
    let outcome = super::engine::switch_audio_native(&mut ps, &mut pa, 1, SHARED.playpos_ns.load(Relaxed));
    assert_eq!(outcome, super::engine::ReloadOutcome::NoRoute);
    assert!(pa.engine().is_some(), "engine unchanged by the refused reload");

    // End: pipeline EOS at a known duration sets the shared ended fact.
    if let Some(e) = pa.engine() {
        e.eos_pushed = true;
    }
    SHARED.pipeline_eos.store(true, Relaxed);
    frame(&mut ps, &mut pa, &mut now);
    assert!(SHARED.ended.load(Relaxed), "ended on pipeline EOS");

    // Stop: the slot empties.
    crate::player::stop_bufferfeed(&mut ps, &mut pa);
    assert!(!pa.is_live(), "stop emptied the feed slot");

    // Restore the process-wide state the rig touched (the pump tests' Drop shape).
    crate::player::set_native_seek_refused(false);
    crate::player::set_seek_mode(super::SeekMode::Segment);
    crate::player::ffi_host::reset_seek_probe_for_test(None);
    crate::player::ffi_host::reset_native_lifecycle_for_test();
    crate::player::ffi_host::force_clocksink_for_test(false);
    crate::player::ffi_host::force_object_ready_for_test(false);
    SHARED.test_force_native_idle();
    SHARED.reset_session();
    TX.reset();
    crate::route::reset_player_control_for_test(crate::route::idle_session_for_test());
}

// ---- Container-snapshot audio mapping (device file 04a78e19…) ----
//
// Container (Jellyfin/ffprobe) order: [dts 6 eng (sid 2), ac3 6 ita (sid 3)].
// Service `sourceInfo` order is INVERTED: [ac3 6 it, dts 6 en], so container ordinal 0
// (DTS English) is service index 1 and ordinal 1 (AC3 Italian) is service index 0. The
// id-identity map used to confirm "ac3" while reporting the DTS pick; these cases pin the
// descriptor map through startup, the already-selected fast path, and hot switches.

/// The device file's container facts, frozen as `route::AudioTrackFacts` rows.
fn facts_04a78e19() -> Vec<crate::route::AudioTrackFacts> {
    vec![
        crate::route::AudioTrackFacts {
            ordinal: 0,
            codec: "dts".into(),
            channels: 6,
            lang_code: "eng".into(),
            sid: 2,
        },
        crate::route::AudioTrackFacts {
            ordinal: 1,
            codec: "ac3".into(),
            channels: 6,
            lang_code: "ita".into(),
            sid: 3,
        },
    ]
}

/// The device file's service list: AC3 Italian FIRST, DTS English second, PIDs sanitized
/// away (`pid:-1`) and indices left to the fallback positions `0..n`.
const SOURCE_04A78E19: &str = r#"{"sourceInfo":{"numPrograms":1,"programInfo":[{"audioTrackInfo":[{"codec":"ac3","channels":6,"language":"it","pid":-1},{"codec":"dts","channels":6,"language":"en","pid":-1}]}],"mediaId":"m1"}}"#;

/// Pre-play startup for `04a78e19…` with the viewer's DTS-English pick (container ordinal
/// 0): the service starts on the Italian AC3 (`audioInfo track 0` = service index 0), so
/// the settle must send `selectTrack` index **1** — never confirm the AC3 as the pick —
/// and `play` waits for the `trackSelected` confirmation naming DTS.
#[test]
fn snapshot_startup_dts_english_selects_service_index_1() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    crate::route::set_cur_audio_tracks_for_test(&mut ps, facts_04a78e19());
    let mut session = begun_with_resume(90_000_000_000, None, None);
    session.require_startup_audio_settle();
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    assert_eq!(session.state(), SessionState::WindowReady, "premise: load sent");
    let load = session.client_mut().transport().request_of("load");
    session.client_mut().transport().queue(
        load,
        "load",
        r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 11);
    assert_eq!(session.state(), SessionState::Loaded, "premise: loaded, never played");
    let sub = session.client_mut().transport().request_of("subscribe");
    // The viewer's pre-play pick: DTS English, container ordinal 0. Device order: the
    // single-track audioInfo (track 0 = the service's AC3 Italian) lands BEFORE sourceInfo.
    SHARED.desired_audio_idx.store(0, Relaxed);
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    let before_log = eventlog_len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 12);
    assert!(matches!(outcome, UriPumpOutcome::Live), "waiting for sourceInfo");
    assert!(session.awaiting_startup_audio(), "premise: handshake still open");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "no play before the mapping can run"
    );
    session.client_mut().transport().queue(sub, "subscribe", SOURCE_04A78E19);
    let outcome = pump(&mut ps, &mut session, &mut glue, 13);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the settle sends in place, no stop");
    assert!(session.tracks_follow_source(), "premise: the single report fused onto sourceInfo");
    assert_eq!(session.tracks().len(), 2, "premise: two service rows");
    assert_eq!(session.tracks()[0].codec, "ac3", "premise: service 0 is the Italian AC3");
    assert_eq!(session.tracks()[1].codec, "dts", "premise: service 1 is the English DTS");
    assert_eq!(session.selected_audio(), Some(0), "sent is not landed: still the AC3");
    let sent = &session.client_mut().transport().sent;
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "DTS English (container 0) selects service index 1: {sent:?}"
    );
    assert!(
        !sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":0")),
        "the AC3 the service already plays is never re-selected as the DTS pick: {sent:?}"
    );
    assert!(
        !sent.iter().any(|(_, m, _)| m == "play"),
        "still no play: the sent selection has not been confirmed"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(!tail.contains("audio confirmed"), "no premature (wrong-track) T8: {tail:?}");
    assert!(!tail.contains("map declined"), "the forced snapshot map must not decline: {tail:?}");
    let outcome = pump(&mut ps, &mut session, &mut glue, 14);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "no play while the selection verification is in flight"
    );
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 15);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "the ack alone does not release play"
    );
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 16);
    assert_eq!(session.selected_audio(), Some(1), "trackSelected confirmed the DTS pick");
    assert!(
        session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "play follows select + confirmation, in that order"
    );
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff for a forced snapshot startup pick"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("audio confirmed index=1 want=dts/5.1 got=dts/5.1 via=trackselected"),
        "T8 names the DTS the viewer picked, at the service index: {tail:?}"
    );
    assert!(
        !tail.contains("want=ac3"),
        "the Italian AC3 is never confirmed as the DTS pick: {tail:?}"
    );
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// The same file with the viewer's AC3-Italian pick (container ordinal 1): its service
/// index is 0, which `audioInfo` already reports selected — the settle sends NOTHING and
/// confirms `ac3/5.1` at index 0, never a DTS line.
#[test]
fn snapshot_startup_ac3_italian_already_selected_sends_nothing() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let mut ps = crate::route::PlaybackSession::default();
    crate::route::set_cur_audio_tracks_for_test(&mut ps, facts_04a78e19());
    let mut session = begun_with_resume(90_000_000_000, None, None);
    session.require_startup_audio_settle();
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    let load = session.client_mut().transport().request_of("load");
    session.client_mut().transport().queue(
        load,
        "load",
        r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 11);
    assert_eq!(session.state(), SessionState::Loaded, "premise: loaded, never played");
    let sub = session.client_mut().transport().request_of("subscribe");
    SHARED.desired_audio_idx.store(1, Relaxed);
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 12);
    assert!(session.awaiting_startup_audio(), "premise: waiting for sourceInfo");
    let before_log = eventlog_len();
    session.client_mut().transport().queue(sub, "subscribe", SOURCE_04A78E19);
    let outcome = pump(&mut ps, &mut session, &mut glue, 13);
    assert!(matches!(outcome, UriPumpOutcome::Live), "settled in place, no stop");
    assert!(session.tracks_follow_source(), "premise: the fused service list");
    assert_eq!(session.selected_audio(), Some(0), "premise: service 0 (AC3) is playing");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "selectTrack"),
        "the already-selected Italian AC3 sends no selectTrack"
    );
    // The handshake closed on the kept track, so play follows and the deferred T8 speaks
    // for the AC3 — in the service domain, at index 0.
    pump(&mut ps, &mut session, &mut glue, 14);
    pump(&mut ps, &mut session, &mut glue, 15);
    assert!(
        session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "play"),
        "play follows the settled startup choice"
    );
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff for the already-selected pick"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("audio confirmed index=0 want=ac3/5.1 got=ac3/5.1 via=audioinfo"),
        "T8 confirms the Italian AC3 at service index 0: {tail:?}"
    );
    assert!(!tail.contains("want=dts"), "no DTS confirmation for the AC3 pick: {tail:?}");
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// Hot switch on the inverted file, both ways: claiming container ordinal 0 (DTS English)
/// sends service index 1 and confirms `dts/5.1`; claiming ordinal 1 (AC3 Italian) sends
/// service index 0 and confirms `ac3/5.1`. The mailbox stays in container ordinals, the
/// wire and T8 in service indices.
#[test]
fn snapshot_hot_switch_between_inverted_service_order() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_cur_audio_tracks_for_test(&mut ps, facts_04a78e19());
    queue_tracks(&mut session, SOURCE_04A78E19, r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#);
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert_eq!(session.state(), SessionState::Playing, "premise: playing");
    assert_eq!(session.selected_audio(), Some(0), "premise: service 0 (AC3 Italian) playing");
    crate::route::reset_player_control_for_test(&ps);
    // Claim container ordinal 0: DTS English -> service index 1.
    SHARED.desired_audio_idx.store(0, Relaxed);
    crate::route::request_user_route_intent(&ps, crate::route::UserRouteIntent::NativeAudioReload);
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 31);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the claim is serviced in place");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "DTS English (container 0) selects service index 1: {sent:?}"
    );
    assert!(
        !sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":0")),
        "the container ordinal is never sent as the service index: {sent:?}"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(tail.contains("player: TV-player audio switch sent"), "switch-sent line: {tail:?}");
    assert!(crate::route::pending_route_start().is_none(), "the claim closed in place");
    assert_eq!(session.selected_audio(), Some(0), "sent is not landed");
    let select = session.client_mut().transport().request_of("selectTrack");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 32);
    assert_eq!(session.selected_audio(), Some(0), "the ack alone does not land it");
    let before_log = eventlog_len();
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 33);
    assert_eq!(session.selected_audio(), Some(1), "the DTS switch landed");
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("audio confirmed index=1 want=dts/5.1 got=dts/5.1 via=trackselected"),
        "T8 names DTS at service index 1: {tail:?}"
    );
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 34);
    assert_eq!(session.state(), SessionState::Playing, "premise: playing again");
    // Claim container ordinal 1 back: AC3 Italian -> service index 0.
    SHARED.desired_audio_idx.store(1, Relaxed);
    crate::route::request_user_route_intent(&ps, crate::route::UserRouteIntent::NativeAudioReload);
    let before = session.client_mut().transport().sent.len();
    let outcome = pump(&mut ps, &mut session, &mut glue, 35);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the return claim is serviced in place");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":0")),
        "AC3 Italian (container 1) selects service index 0: {sent:?}"
    );
    assert_eq!(session.selected_audio(), Some(1), "sent is not landed");
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 36);
    let before_log = eventlog_len();
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":0},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 37);
    assert_eq!(session.selected_audio(), Some(0), "the return switch landed");
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("audio confirmed index=0 want=ac3/5.1 got=ac3/5.1 via=trackselected"),
        "T8 names AC3 at service index 0: {tail:?}"
    );
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff for either snapshot hot switch"
    );
    SHARED.desired_audio_idx.store(-1, Relaxed);
}

/// The DTS:X duplicate shape through the snapshot: container `[dts 8 en, ac3 2 en,
/// ac3 2 en]`, service the same order. Switching first AC3 → second AC3 (container
/// ordinals 1 → 2) sends index 1 then index 2 — occurrence pairing under exact multiset
/// coincidence, where the strict `map_tracks` would decline `Ambiguous`.
#[test]
fn snapshot_duplicate_ac3_second_occurrence_selects_index_2() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_cur_audio_tracks_for_test(
        &mut ps,
        vec![
            crate::route::AudioTrackFacts { ordinal: 0, codec: "dts".into(), channels: 8, lang_code: "eng".into(), sid: 11 },
            crate::route::AudioTrackFacts { ordinal: 1, codec: "ac3".into(), channels: 2, lang_code: "eng".into(), sid: 12 },
            crate::route::AudioTrackFacts { ordinal: 2, codec: "ac3".into(), channels: 2, lang_code: "eng".into(), sid: 13 },
        ],
    );
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"codec":"dts","channels":8,"language":"en","pid":-1},{"codec":"ac3","channels":2,"language":"en","pid":-1},{"codec":"ac3","channels":2,"language":"en","pid":-1}]}}"#,
        r#"{"audioInfo":{"track":0,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(session.tracks_follow_source(), "premise: the fused list");
    assert_eq!(session.selected_audio(), Some(0), "premise: DTS playing");
    // First AC3 occurrence (container ordinal 1) -> service index 1.
    let before = session.client_mut().transport().sent.len();
    switch_audio_uri(&ps, &mut session, 1, 100).expect("duplicate snapshot map is forced");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":1")),
        "ordinal 1 selects service index 1: {sent:?}"
    );
    let select = session.client_mut().transport().request_of("selectTrack");
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 101);
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":1},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 102);
    assert_eq!(session.selected_audio(), Some(1), "the first AC3 landed");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 103);
    assert_eq!(session.state(), SessionState::Playing, "premise: playing again");
    // Second AC3 occurrence (container ordinal 2) -> service index 2.
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    switch_audio_uri(&ps, &mut session, 2, 104).expect("the second occurrence pairs by order");
    let sent = &session.client_mut().transport().sent[before..];
    assert!(
        sent.iter().any(|(_, m, p)| m == "selectTrack" && p.contains("\"index\":2")),
        "ordinal 2 selects service index 2 despite the identical descriptor: {sent:?}"
    );
    let select = session.client_mut().transport().request_of("selectTrack");
    session
        .client_mut()
        .transport()
        .queue(select, "selectTrack", r#"{"returnValue":true,"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 105);
    assert_eq!(session.selected_audio(), Some(1), "the ack alone does not land it");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"trackSelected":{"type":"audio","index":2},"mediaId":"m1"}"#);
    pump(&mut ps, &mut session, &mut glue, 106);
    assert_eq!(session.selected_audio(), Some(2), "the second AC3 landed");
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("audio confirmed index=2 want=ac3/2.0 got=ac3/2.0 via=trackselected"),
        "T8 confirms the second AC3 at index 2: {tail:?}"
    );
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff for a duplicate-descriptor snapshot switch"
    );
}

/// A snapshot whose canonical multiset does NOT coincide with the service list declines
/// in the closed vocabulary and sends nothing — never a guessed track.
#[test]
fn snapshot_multiset_mismatch_declines_without_sending() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_cur_audio_tracks_for_test(&mut ps, facts_04a78e19());
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"DTS","channels":6,"language":"en"},{"index":1,"codec":"AAC","channels":2,"language":"en"}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"DTS","channels":6},{"index":1,"codec":"AAC","channels":2}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(!session.tracks_follow_source(), "premise: explicit list, snapshot regime still maps");
    let attempt = session.attempt();
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 0, 100),
        Err(TrackMapError::NoMatch),
        "the container AC3 matches nothing the service holds"
    );
    assert!(
        !session.client_mut().transport().sent[before..].iter().any(|(_, m, _)| m == "selectTrack"),
        "a declined snapshot switch sends nothing"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains(&format!("uri#{attempt}: map declined tracks=2 reason=no-match")),
        "the T6 decline speaks: {tail:?}"
    );
}

/// Post-rebase addition: a snapshot whose COUNT disagrees with the service list (the TV
/// lists one track more than the container facts hold) declines `CountMismatch` at the
/// route — T6 spoken with the snapshot count, nothing sent, never a guessed index.
#[test]
fn snapshot_count_mismatch_declines_without_sending() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_cur_audio_tracks_for_test(&mut ps, facts_04a78e19());
    queue_tracks(
        &mut session,
        r#"{"sourceInfo":{"audioTrackInfo":[{"index":0,"codec":"AC3","channels":6,"language":"it"},{"index":1,"codec":"DTS","channels":6,"language":"en"},{"index":2,"codec":"AAC","channels":2,"language":"en"}]}}"#,
        r#"{"audioInfo":{"track":0,"tracks":[{"index":0,"codec":"AC3","channels":6},{"index":1,"codec":"DTS","channels":6},{"index":2,"codec":"AAC","channels":2}],"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 30);
    assert!(!session.tracks_follow_source(), "premise: explicit list, snapshot regime still maps");
    let attempt = session.attempt();
    let before_log = eventlog_len();
    let before = session.client_mut().transport().sent.len();
    assert_eq!(
        switch_audio_uri(&ps, &mut session, 0, 100),
        Err(TrackMapError::CountMismatch),
        "two container facts against three service rows cannot map"
    );
    assert!(
        !session.client_mut().transport().sent[before..].iter().any(|(_, m, _)| m == "selectTrack"),
        "a count-mismatched snapshot switch sends nothing"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains(&format!("uri#{attempt}: map declined tracks=2 reason=count-mismatch")),
        "the T6 decline speaks with the snapshot count: {tail:?}"
    );
}

// ---- Native (TV pipeline) text subtitles ----

/// Pick an embedded TEXT track the way the menu commit does — route commit
/// (which sets `desired_sub_idx` to the render ordinal), the pick's frozen
/// facts restored, the sidecar renderer deselected — with a stated language.
fn set_native_text_pick(
    ps: &mut crate::route::PlaybackSession,
    render_ordinal: i32,
    sid: i64,
    index: i64,
    codec: &str,
    lang: &str,
) {
    crate::route::commit_subtitle_selection(ps, render_ordinal, sid, true);
    crate::route::set_carried_subtitle(
        ps,
        crate::route::CarriedSubtitle {
            sid,
            index,
            codec: codec.to_string(),
            lang: lang.to_string(),
        },
    );
    super::sidecar::deselect();
    assert_eq!(
        crate::player::desired_sub_idx(),
        render_ordinal,
        "premise: the render ordinal under test is staged"
    );
}

/// Queue a `sourceInfo` message for the next pump frame (no direct poll:
/// the production pump path under test must land it itself).
fn queue_source_info_for_pump(session: &mut TestSession, payload: &str) {
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(sub, "subscribe", payload);
}

/// The owner's device case, pre-play: a valid embedded TEXT plan starts no
/// Jellyfin fetch at prepare; once `sourceInfo` answers (the captured
/// four-text-track shape, Italian at render ordinal / `trackNum` 2), the
/// pump sends `selectTrack text index=2` then `setSubtitleEnable true`
/// exactly once, no fetch ever runs, the play never stops, and a second
/// poll resends nothing.
#[test]
fn native_text_preplay_never_fetches_and_selects_once() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nNative never fetched\n".to_vec();
    assert_eq!(
        super::uri_route::prepare_uri_subtitles_async(
            &ps,
            recording_fetch_arc(calls.clone(), Some(srt)),
            || true,
        ),
        Ok(()),
        "the valid text plan clears prepare"
    );
    assert!(!super::uri::text_fetch::has_pending(), "prepare starts no text worker");
    assert!(calls.lock().unwrap().is_empty(), "Jellyfin is not asked at prepare");

    // Before `sourceInfo` answers the pump waits: no fetch, no command.
    let outcome = pump(&mut ps, &mut session, &mut glue, 100);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"text\""), 0);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", ""), 0);
    assert!(calls.lock().unwrap().is_empty(), "no fetch on a guess");

    let attempt = session.attempt();
    let before_log = eventlog_len();
    queue_source_info_for_pump(&mut session, SOURCE_INFO_NATIVE_TEXTS);
    let outcome = pump(&mut ps, &mut session, &mut glue, 101);
    assert!(matches!(outcome, UriPumpOutcome::Live), "the play continues natively");
    assert!(session.source_info_seen(), "premise: sourceInfo landed");
    assert_eq!(session.native_text_track_count(), 4);
    assert_eq!(sent_count(&mut session, "selectTrack", "\"type\":\"text\""), 1);
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":2"), 1);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 1);
    let sent = session.client_mut().transport().sent.clone();
    let select_at = sent.iter().position(|(_, m, _)| m == "selectTrack").unwrap();
    let enable_at = sent.iter().position(|(_, m, _)| m == "setSubtitleEnable").unwrap();
    assert!(select_at < enable_at, "the measured order: select, then enable: {sent:?}");
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains(&format!("uri#{attempt}: select sent kind=text index=2")),
        "T7 speaks kind=text: {tail:?}"
    );
    assert!(
        tail.contains("player: TV-player native text subtitle selected index=2"),
        "one moderate player line at activation: {tail:?}"
    );

    // A second poll resends nothing, starts no fetch, stops nothing: the
    // pipeline draws the track and the app overlay stays deselected. (Had
    // the fallback started instead, its production fetch against the unset
    // test server would have failed into a handoff by now.)
    let outcome = pump(&mut ps, &mut session, &mut glue, 102);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    std::thread::sleep(std::time::Duration::from_millis(20));
    let outcome = pump(&mut ps, &mut session, &mut glue, 103);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"type\":\"text\""), 1);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 1);
    assert!(calls.lock().unwrap().is_empty(), "Jellyfin was never asked for this track");
    assert!(!super::uri::text_fetch::has_pending());
    assert_eq!(super::sidecar::selected_stream_id(), None, "no overlay shadows the native track");
    assert_eq!(session.state(), SessionState::Playing);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff, no stop"
    );
    super::sidecar::reset();
}

/// The native hot-switch sequence: Off -> Italian (select+enable once),
/// Italian -> English (select + enable again: every switch re-enables, so
/// it never depends on the pipeline retracking under a standing enable),
/// -> Italian ordinal 3 (select + enable again), -> Off
/// (`setSubtitleEnable false` once, measured to hide the drawn track),
/// and nothing is resent per frame.
#[test]
fn native_text_hot_switch_sequence_and_off() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    queue_source_info_for_pump(&mut session, SOURCE_INFO_NATIVE_TEXTS);
    let outcome = pump(&mut ps, &mut session, &mut glue, 100);
    assert!(matches!(outcome, UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", ""), 0, "Off sends nothing");

    // Off -> Italian ordinal 2.
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 110), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":2"), 1);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 1);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 111), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"type\":\"text\""), 1, "not per frame");

    // Italian -> English ordinal 0: select + enable again (idempotent).
    set_native_text_pick(&mut ps, 0, 7, 3, "srt", "eng");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 112), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":0"), 1);
    assert_eq!(
        sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"),
        2,
        "every native switch re-enables, on top of the select"
    );

    // English -> Italian ordinal 3: select + enable again.
    set_native_text_pick(&mut ps, 3, 10, 6, "ass", "ita");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 113), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":3"), 1);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 3);

    // -> Off: one disable, then silence.
    crate::route::commit_subtitle_selection(&mut ps, -1, 0, true);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 114), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":false"), 1);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 115), UriPumpOutcome::Live));
    assert_eq!(
        sent_count(&mut session, "setSubtitleEnable", "\"enable\":false"),
        1,
        "the disable is sent once"
    );
    assert!(!super::uri::text_fetch::has_pending(), "no fetch ran anywhere in the sequence");
    assert_eq!(session.state(), SessionState::Playing);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "the play never stopped"
    );
    super::sidecar::reset();
}

/// Native text <-> PGS <-> sidecar transitions: leaving native always hides
/// it first (`enable:false`, once), the other source then owns the screen,
/// and coming back re-selects + re-enables without any Jellyfin text fetch.
#[test]
fn native_text_to_pgs_and_sidecar_and_back() {
    let _serial = nj_base::testlock::serial();
    let _guard = PgsGuard;
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    queue_source_info_for_pump(&mut session, SOURCE_INFO_NATIVE_TEXTS);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 100), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 1);

    // Native -> PGS: disable first (once), then the usual PGS worker path.
    set_native_text_pick(&mut ps, 1, 11, 4, "pgs", "eng");
    let pgs_calls = Arc::new(Mutex::new(Vec::new()));
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        110,
        recording_fetch_arc(pgs_calls.clone(), Some(synthetic_pgs())),
        || true,
    );
    assert_eq!(
        sent_count(&mut session, "setSubtitleEnable", "\"enable\":false"),
        1,
        "the native track is hidden before the PGS fetch starts"
    );
    assert!(
        pump_until_pgs_installed(&mut ps, &mut session, &mut glue, &pgs_id(4, 11), 111),
        "the PGS pick installs as before"
    );
    assert_eq!(pgs_calls.lock().unwrap().len(), 1, "the PGS stream fetched exactly once");

    // PGS -> native Italian: the bitmap source stops, select+enable go out.
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 120), UriPumpOutcome::Live));
    assert!(!super::uri::pgs::is_installed_for(&pgs_id(4, 11)), "the PGS source stopped");
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":2"), 2);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 2);

    // Native -> sidecar: hidden once, the sidecar selection stands.
    crate::route::commit_subtitle_selection(&mut ps, -1, 12, false);
    super::sidecar::select_without_fetch_for_test(12);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 121), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":false"), 2);
    assert_eq!(super::sidecar::selected_stream_id(), Some(12));

    // Sidecar -> native English (ordinal 1): sidecar deselected, select+enable.
    set_native_text_pick(&mut ps, 1, 8, 4, "srt", "eng");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 122), UriPumpOutcome::Live));
    assert_eq!(super::sidecar::selected_stream_id(), None, "the sidecar pick gave way");
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":1"), 1);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 3);
    assert_eq!(session.state(), SessionState::Playing);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no transition ever stopped the play"
    );
    super::sidecar::reset();
}

/// The stated-empty `sourceInfo` (the TV exposes no text tracks): the
/// pump's decision starts the existing bounded fetch and the app renderer
/// draws the track — no native command is ever sent.
#[test]
fn native_fallback_when_tv_exposes_no_text_tracks() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nFallback cue\n".to_vec();
    start_text_fallback_via_pump(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), Some(srt)),
    );
    assert!(super::uri::text_fetch::has_pending(), "the fallback worker started");
    assert!(
        pump_until_text_installed(&mut ps, &mut session, &mut glue, 9, 110),
        "the overlay installs the fallback track"
    );
    assert!(installed_sidecar_script().contains("Fallback cue"));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"text\""), 0, "no wrong native select");
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", ""), 0);
    assert_eq!(calls.lock().unwrap().len(), 1, "fetched exactly once, by the pump's decision");
    assert_eq!(session.state(), SessionState::Playing);
    super::sidecar::reset();
}

/// An uncertain mapping never guesses a native track: a language that does
/// not match the `trackNum` the ordinal names, and an ordinal the TV does
/// not list at all, both fall back to the fetch with no select sent.
#[test]
fn native_fallback_when_the_mapping_is_uncertain() {
    let _serial = nj_base::testlock::serial();
    // Language mismatch: ordinal 2 is the Italian track, the pick is English.
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "eng");
    queue_source_info(&mut session, SOURCE_INFO_NATIVE_TEXTS, 99);
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nMismatch fallback\n".to_vec();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(srt)),
        || true,
    );
    assert!(super::uri::text_fetch::has_pending(), "the mismatch fell back to the fetch");
    assert!(pump_until_text_installed(&mut ps, &mut session, &mut glue, 9, 110));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"text\""), 0, "no wrong select sent");
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", ""), 0);
    super::sidecar::reset();

    // No such trackNum: ordinal 9 is not among the TV's 0..3.
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 9, 9, 5, "srt", "ita");
    queue_source_info(&mut session, SOURCE_INFO_NATIVE_TEXTS, 99);
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nMissing fallback\n".to_vec();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(srt)),
        || true,
    );
    assert!(super::uri::text_fetch::has_pending(), "the missing track fell back to the fetch");
    assert!(pump_until_text_installed(&mut ps, &mut session, &mut glue, 9, 110));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"text\""), 0);
    assert_eq!(session.state(), SessionState::Playing);
    super::sidecar::reset();
}

/// A synchronously refused native command falls back to the overlay once —
/// the pick is marked refused, so no later frame retries the command (no
/// loop, no spam), and the play never hands off.
#[test]
fn native_sync_refusal_falls_back_once_without_looping() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    session.client_mut().transport().fail_native_text = true;
    queue_source_info(&mut session, SOURCE_INFO_NATIVE_TEXTS, 99);
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nRefused select fallback\n".to_vec();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(srt)),
        || true,
    );
    assert_eq!(
        session.client_mut().transport().native_text_calls.get(),
        1,
        "the select was attempted once (the enable is never attempted after it)"
    );
    assert!(super::uri::text_fetch::has_pending(), "the overlay fallback started");
    assert!(
        pump_until_text_installed(&mut ps, &mut session, &mut glue, 9, 110),
        "the fallback installs"
    );
    for now in 200..210_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert_eq!(
        session.client_mut().transport().native_text_calls.get(),
        1,
        "never retried per frame"
    );
    assert_eq!(session.state(), SessionState::Playing);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "a refused native command never hands off"
    );
    super::sidecar::reset();

    // The enable refused instead (select sent): same one-shot fallback.
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    session.client_mut().transport().fail_subtitle_enable = true;
    queue_source_info(&mut session, SOURCE_INFO_NATIVE_TEXTS, 99);
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nRefused enable fallback\n".to_vec();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(srt)),
        || true,
    );
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":2"), 1, "the select went out");
    assert_eq!(
        session.client_mut().transport().native_text_calls.get(),
        2,
        "the enable was attempted once, plus the cleanup disable after it failed"
    );
    assert!(
        super::uri::text_fetch::has_pending(),
        "the overlay fallback started in the same frame, no enabled state left"
    );
    assert!(pump_until_text_installed(&mut ps, &mut session, &mut glue, 9, 110));
    for now in 200..210_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert_eq!(session.client_mut().transport().native_text_calls.get(), 2, "never retried");
    assert_eq!(session.state(), SessionState::Playing);
    super::sidecar::reset();
}

/// A native command refused BY REPLY (the measured service shape for a bad
/// call) latches instead of failing the play: the glue marks the pick
/// refused, hides the half-enabled track, and the overlay fallback installs
/// — no handoff, no retry. (An enable refusal speaks no T7: it is not a
/// selectTrack outcome; the select-refusal twin below does.)
#[test]
fn native_async_refusal_falls_back_without_handoff() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    queue_source_info_for_pump(&mut session, SOURCE_INFO_NATIVE_TEXTS);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 100), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 1);
    let before_log = eventlog_len();

    // The service refuses the enable by reply.
    let enable = session.client_mut().transport().request_of("setSubtitleEnable");
    session.client_mut().transport().queue(
        enable,
        "setSubtitleEnable",
        r#"{"returnValue":false,"mediaId":"m1","error":{"errorCode":200,"errorText":"refused"}}"#,
    );
    let _ = session.poll(101, &mt());
    assert_eq!(session.state(), SessionState::Playing, "the refusal is not fatal");

    // The glue answers the latch with the overlay fallback in the same frame.
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nAsync refused fallback\n".to_vec();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        102,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(srt)),
        || true,
    );
    assert_eq!(
        sent_count(&mut session, "setSubtitleEnable", "\"enable\":false"),
        1,
        "the half-enabled native track is hidden before the overlay takes over"
    );
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains("player: TV-player native text subtitle refused"),
        "the glue speaks the refusal once: {tail:?}"
    );
    assert!(
        !tail.contains("select refused kind=text"),
        "an enable refusal is not mislabelled as a select refusal: {tail:?}"
    );
    assert!(super::uri::text_fetch::has_pending(), "the fallback fetch started");
    assert!(pump_until_text_installed(&mut ps, &mut session, &mut glue, 9, 110));
    for now in 200..210_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert_eq!(sent_count(&mut session, "selectTrack", "\"type\":\"text\""), 1, "never retried");
    assert_eq!(session.state(), SessionState::Playing);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff for a refused text command"
    );
    super::sidecar::reset();
}

/// A `sourceInfo` that never arrives must not strand the subtitle: the
/// pump waits undecided (no fetch), then the bounded wait expires into the
/// fallback fetch — whose failure is the one ordinary handoff.
#[test]
fn native_decision_times_out_into_the_fallback_fetch() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 100), UriPumpOutcome::Live));
    assert!(!super::uri::text_fetch::has_pending(), "undecided: waiting for sourceInfo");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 100 + 9_999), UriPumpOutcome::Live));
    assert!(!super::uri::text_fetch::has_pending(), "still inside the bounded wait");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 100 + 10_000), UriPumpOutcome::Live));
    assert!(
        super::uri::text_fetch::has_pending(),
        "the bounded wait expired into the fallback fetch (production fetch: unset server)"
    );
    // That fetch fails (no server in this rig): the one handoff, as always.
    let mut outcome = UriPumpOutcome::Live;
    for step in 0..300_u64 {
        std::thread::sleep(std::time::Duration::from_millis(1));
        outcome = pump(&mut ps, &mut session, &mut glue, 10_200 + step);
        if matches!(outcome, UriPumpOutcome::HandedOff { .. }) {
            break;
        }
    }
    assert!(
        matches!(outcome, UriPumpOutcome::HandedOff { reason: RuntimeReason::SubtitleUnobtainable, .. }),
        "the timed-out fallback failure hands off once"
    );
    super::sidecar::reset();
}

/// Activation is gated on `Playing` — the only state in which the device
/// pair (`selectTrack text` + `setSubtitleEnable true`) was measured to
/// draw: with `sourceInfo` already answered in `Loaded` (before any play
/// was even sent) the pump sends nothing and starts no fetch; once the
/// play reaches `Playing`, select+enable go out exactly once, in order.
#[test]
fn native_activation_waits_for_playing() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let mut ps = crate::route::PlaybackSession::default();
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    let mut session = begun(90_000_000_000, None);
    let mut glue = UriGlue::default();
    pump(&mut ps, &mut session, &mut glue, 10);
    assert_eq!(session.state(), SessionState::WindowReady, "premise: load sent");
    let load = session.client_mut().transport().request_of("load");
    session
        .client_mut()
        .transport()
        .queue(load, "load", r#"{"returnValue":true,"mediaId":"m1","loadCompleted":true}"#);
    pump(&mut ps, &mut session, &mut glue, 11);
    assert_eq!(session.state(), SessionState::Loaded, "premise: loaded, not playing");

    // `sourceInfo` answers now — before `audioInfo`, before play, before
    // playing: still nothing is sent and no fetch starts.
    queue_source_info_for_pump(&mut session, SOURCE_INFO_NATIVE_TEXTS);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 12), UriPumpOutcome::Live));
    assert!(session.source_info_seen(), "premise: sourceInfo landed in Loaded");
    assert_eq!(sent_count(&mut session, "selectTrack", "\"text\""), 0, "no select before Playing");
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", ""), 0);
    assert!(!super::uri::text_fetch::has_pending(), "no fetch on the wait either");

    // `audioInfo`, then the play send (`PlaySent`): still gated.
    let sub = session.client_mut().transport().request_of("subscribe");
    session.client_mut().transport().queue(
        sub,
        "subscribe",
        r#"{"audioInfo":{"track":0,"codec":"AAC","channels":2,"mediaId":"m1"}}"#,
    );
    pump(&mut ps, &mut session, &mut glue, 13);
    pump(&mut ps, &mut session, &mut glue, 14);
    assert_eq!(session.state(), SessionState::PlaySent, "premise: play sent, not yet playing");
    assert_eq!(sent_count(&mut session, "selectTrack", "\"text\""), 0, "PlaySent is not enough");

    // `playing` lands: this very frame activates natively, once, in order.
    let play = session.client_mut().transport().request_of("play");
    session
        .client_mut()
        .transport()
        .queue(play, "play", r#"{"returnValue":true,"mediaId":"m1"}"#);
    let sub = session.client_mut().transport().request_of("subscribe");
    session
        .client_mut()
        .transport()
        .queue(sub, "subscribe", r#"{"playing":true,"mediaId":"m1"}"#);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 15), UriPumpOutcome::Live));
    assert_eq!(session.state(), SessionState::Playing);
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":2"), 1);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 1);
    let sent = session.client_mut().transport().sent.clone();
    let select_at = sent.iter().position(|(_, m, _)| m == "selectTrack").unwrap();
    let enable_at = sent.iter().position(|(_, m, _)| m == "setSubtitleEnable").unwrap();
    assert!(select_at < enable_at, "select, then enable: {sent:?}");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 16), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"type\":\"text\""), 1, "once only");
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 1);
    assert!(!super::uri::text_fetch::has_pending(), "the native path never fetched");
    super::sidecar::reset();
}

/// The select-refusal twin of the async enable test: a `selectTrack text`
/// refused by reply latches with its track, speaks T7 refused kind=text,
/// and the glue falls back to the overlay — no handoff, no retry.
#[test]
fn native_async_select_refusal_falls_back_without_handoff() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    queue_source_info_for_pump(&mut session, SOURCE_INFO_NATIVE_TEXTS);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 100), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":2"), 1);
    let attempt = session.attempt();
    let before_log = eventlog_len();

    let select = session.client_mut().transport().request_of("selectTrack");
    session.client_mut().transport().queue(
        select,
        "selectTrack",
        r#"{"returnValue":false,"mediaId":"m1","error":{"errorCode":200,"errorText":"refused"}}"#,
    );
    let _ = session.poll(101, &mt());
    assert_eq!(session.state(), SessionState::Playing, "the refusal is not fatal");
    let tail = eventlog_tail_from(before_log);
    assert!(
        tail.contains(&format!("uri#{attempt}: select refused kind=text index=2 code=200")),
        "T7 refused speaks for the select, on its track: {tail:?}"
    );

    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nAsync select refused fallback\n".to_vec();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        102,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(srt)),
        || true,
    );
    assert_eq!(
        sent_count(&mut session, "setSubtitleEnable", "\"enable\":false"),
        1,
        "the half-armed native track is hidden before the overlay takes over"
    );
    assert!(super::uri::text_fetch::has_pending(), "the fallback fetch started");
    assert!(pump_until_text_installed(&mut ps, &mut session, &mut glue, 9, 110));
    for now in 200..210_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert_eq!(sent_count(&mut session, "selectTrack", "\"type\":\"text\""), 1, "never retried");
    assert_eq!(session.state(), SessionState::Playing);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff for a refused text select"
    );
    super::sidecar::reset();
}

/// A late refusal of an OLD disable must not contaminate the new pick:
/// native Italian -> Off (disable sent) -> native English (activated),
/// and only then does the disable's refusal reply land. It is attributed
/// to the Italian track (captured at send time), recognised as stale
/// against the now-enabled English track, and ignored: no fallback
/// fetch, no extra commands, the English native subtitle stands.
#[test]
fn stale_disable_refusal_does_not_contaminate_the_new_pick() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    queue_source_info_for_pump(&mut session, SOURCE_INFO_NATIVE_TEXTS);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 100), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":2"), 1);

    // Off: the disable goes out; remember its request id.
    crate::route::commit_subtitle_selection(&mut ps, -1, 0, true);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 110), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":false"), 1);
    let disable = session.client_mut().transport().request_of("setSubtitleEnable");

    // Immediately a new native pick (English ordinal 0) activates.
    set_native_text_pick(&mut ps, 0, 7, 3, "srt", "eng");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 111), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":0"), 1);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 2);

    // Now the old disable's refusal lands.
    session.client_mut().transport().queue(
        disable,
        "setSubtitleEnable",
        r#"{"returnValue":false,"mediaId":"m1","error":{"errorCode":200,"errorText":"refused"}}"#,
    );
    let _ = session.poll(112, &mt());
    assert_eq!(session.state(), SessionState::Playing, "the stale refusal is not fatal");
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 113), UriPumpOutcome::Live));
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 114), UriPumpOutcome::Live));
    assert!(
        !super::uri::text_fetch::has_pending(),
        "no fallback fetch: the new pick was not marked refused"
    );
    assert_eq!(sent_count(&mut session, "selectTrack", "\"type\":\"text\""), 2, "no resend");
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 2);
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":false"), 1);
    assert_eq!(super::sidecar::selected_stream_id(), None, "the native English pick stands");
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff"
    );
    super::sidecar::reset();
}

/// A disable that fails on the Off transition is spoken once and clears
/// the glue state incoherence-free: logged a single time, never retried
/// per frame, the play continues.
#[test]
fn native_disable_failure_on_off_logs_once_and_clears() {
    let _serial = nj_base::testlock::serial();
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    queue_source_info_for_pump(&mut session, SOURCE_INFO_NATIVE_TEXTS);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 100), UriPumpOutcome::Live));
    assert_eq!(sent_count(&mut session, "setSubtitleEnable", "\"enable\":true"), 1);

    session.client_mut().transport().fail_subtitle_enable = true;
    let before_log = eventlog_len();
    crate::route::commit_subtitle_selection(&mut ps, -1, 0, true);
    assert!(matches!(pump(&mut ps, &mut session, &mut glue, 110), UriPumpOutcome::Live));
    assert_eq!(
        session.client_mut().transport().native_text_calls.get(),
        1,
        "the disable was attempted once"
    );
    for now in 111..120_u64 {
        pump(&mut ps, &mut session, &mut glue, now);
    }
    assert_eq!(
        session.client_mut().transport().native_text_calls.get(),
        1,
        "a failed disable is never retried per frame"
    );
    let tail = eventlog_tail_from(before_log);
    assert_eq!(
        tail.matches("native text subtitle disable unavailable").count(),
        1,
        "exactly one log line for the failed disable:\n{tail}"
    );
    assert_eq!(session.state(), SessionState::Playing);
    assert!(
        !session.client_mut().transport().sent.iter().any(|(_, m, _)| m == "unload"),
        "no handoff"
    );
    super::sidecar::reset();
}

/// A TV track with no language code is judged by its `languageName` for
/// real: "Italian" matches the Italian pick (native), "French" does not
/// (fallback — a stated different name is never waved through).
#[test]
fn native_language_name_matching_when_the_code_is_missing() {
    let named_source_info = |name: &str| {
        format!(
            r#"{{"sourceInfo":{{"programInfo":[{{"numSubtitleTracks":1,"subtitleTrackInfo":[{{"trackNum":2,"language":"","type":"text","periodStart":0,"languageName":"{name}"}}]}}]},"mediaId":"m1"}}"#
        )
    };
    let _serial = nj_base::testlock::serial();

    // Name matches.
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    queue_source_info(&mut session, &named_source_info("Italian"), 99);
    let calls = Arc::new(Mutex::new(Vec::new()));
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(calls.clone(), Some(b"x".to_vec())),
        || true,
    );
    assert_eq!(sent_count(&mut session, "selectTrack", "\"index\":2"), 1, "the name matched");
    assert!(!super::uri::text_fetch::has_pending(), "no fallback fetch");
    assert!(calls.lock().unwrap().is_empty());
    super::sidecar::reset();

    // Name differs.
    reset_shared();
    super::sidecar::reset();
    let (mut ps, mut session, mut glue) = playing_session(90_000_000_000);
    crate::route::set_url(
        &mut ps,
        &format!("http://tv.local:8096/Videos/{SUB_ITEM}/stream.mkv?static=true&MediaSourceId={SUB_SOURCE}"),
    );
    set_native_text_pick(&mut ps, 2, 9, 5, "srt", "ita");
    queue_source_info(&mut session, &named_source_info("French"), 99);
    let srt = b"1\n00:00:01,000 --> 00:00:03,000\nName mismatch fallback\n".to_vec();
    super::uri_route::check_embedded_hot_switch_seamed(
        &ps,
        &mut session,
        &mut glue,
        100,
        recording_fetch_arc(Arc::new(Mutex::new(Vec::new())), Some(srt)),
        || true,
    );
    assert_eq!(sent_count(&mut session, "selectTrack", "\"text\""), 0, "no native select");
    assert!(super::uri::text_fetch::has_pending(), "the fallback fetch started");
    assert!(pump_until_text_installed(&mut ps, &mut session, &mut glue, 9, 110));
    assert_eq!(session.state(), SessionState::Playing);
    super::sidecar::reset();
}
