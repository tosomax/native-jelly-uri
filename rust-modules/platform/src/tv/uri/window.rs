//! The exported window a URI play renders into: create / place / release.
//!
//! Behaviour derives from observations of the LG player on exported-window firmware
//! (webOS 5+): the window is created *before* the `load` that names it in
//! `option.windowId`, the destination is always the full 1920x1080 canvas, and only the
//! source rectangle follows the coded size once `videoInfo` reports it. The create/place
//! sequence itself is Plyn's (`backend.rs` there, GPL-3.0-or-later), adapted here.
//!
//! PLAN-DEVIATION: the plan places `SDL_webOS*ExportedWindow` calls in this file. This
//! repository already has that binding: the `VideoSink` seam (`super::sink`, implemented
//! by the webOS port over `src/starfish.c`'s `SDL_webOS*ExportedWindow` calls) is the one
//! sanctioned door, and the task forbids new `unsafe` FFI outside it. So this module wraps
//! the existing sink verbs — `create_window` / `place_window` / `destroy_window`, called
//! only under a `MainThread` token exactly as `player/` calls them — and adds the pure
//! placement geometry. No new FFI is declared here.

use nj_base::task::MainThread;
use std::ffi::CStr;

/// The canvas every URI play places into: the television's 1920x1080 composition surface.
pub const CANVAS: (u32, u32) = (1920, 1080);

/// One `place_window` rectangle set, in the sink's argument order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub src_w: i32,
    pub src_h: i32,
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_w: i32,
    pub dst_h: i32,
}

/// Where the window goes: destination is the whole canvas; the source is the coded size
/// when `videoInfo` has reported one (non-zero), else the canvas itself — the first
/// frames then come out of a canvas-sized source until the real size arrives, which the
/// reference implementation measured as harmless.
/// Largest coded source rectangle accepted from `videoInfo` (8K). Legitimate coded
/// sizes exceed the canvas (a 3840x1608 source on the 1920x1080 canvas is measured
/// device behaviour), so the clamp is against absurd values, not the canvas; a zero
/// dimension is degenerate and falls back to the canvas without overwriting a good
/// source (red team §2).
pub const MAX_CODED: (u32, u32) = (7680, 4320);

pub fn placement(coded: Option<(u32, u32)>) -> Placement {
    let (src_w, src_h) = coded
        .filter(|(w, h)| *w > 0 && *h > 0)
        .map(|(w, h)| (w.min(MAX_CODED.0), h.min(MAX_CODED.1)))
        .unwrap_or(CANVAS);
    Placement {
        src_w: src_w as i32,
        src_h: src_h as i32,
        dst_x: 0,
        dst_y: 0,
        dst_w: CANVAS.0 as i32,
        dst_h: CANVAS.1 as i32,
    }
}

/// The exported-window operations a URI play needs, behind a trait so the state machine
/// and its tests never touch the sink. Every verb runs on the main thread, witnessed by
/// the token — the sink's own rule.
pub trait ExportedWindow {
    /// Create the window and return its id, ready for `option.windowId`. `None` when the
    /// set has no exported binding or creation failed. Calling again while one is live
    /// returns the live id.
    fn create(&mut self, mt: &MainThread) -> Option<String>;
    /// Place the live window for `coded` (see [`placement`]). Returns the sink's
    /// verdict (`rv`), which the T4 diagnostic line carries verbatim.
    fn place(&mut self, mt: &MainThread, coded: Option<(u32, u32)>) -> i32;
    /// Destroy the window this object created. The caller releases only after the bus
    /// release is confirmed (plan: "release the window only after the release is
    /// confirmed"); this verb itself does not check.
    fn release(&mut self, mt: &MainThread);
    /// The id [`create`](Self::create) minted, while the window is live.
    fn window_id(&self) -> Option<&str>;
}

/// [`ExportedWindow`] over the installed video sink — the binding that already exists.
/// The id is copied out of the sink's buffer at creation: its lifetime is the sink's,
/// not ours.
#[derive(Default)]
pub struct SinkExportedWindow {
    id: Option<String>,
}

impl SinkExportedWindow {
    pub fn new() -> Self {
        Self { id: None }
    }
}

impl ExportedWindow for SinkExportedWindow {
    fn create(&mut self, mt: &MainThread) -> Option<String> {
        if let Some(id) = &self.id {
            return Some(id.clone());
        }
        let sink = crate::tv::sink::installed();
        // SAFETY: the sink's create verb, called under the main-thread token it demands;
        // the returned pointer is the sink's own id buffer, valid until destroy (the
        // sink trait's contract), and it is copied at once.
        let raw = unsafe { sink.create_window(mt) };
        if raw.is_null() {
            return None;
        }
        let id = unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned();
        if id.is_empty() {
            return None;
        }
        self.id = Some(id.clone());
        Some(id)
    }

    fn place(&mut self, mt: &MainThread, coded: Option<(u32, u32)>) -> i32 {
        if self.id.is_none() {
            return 0;
        }
        let p = placement(coded);
        let sink = crate::tv::sink::installed();
        // SAFETY: same sink contract as `create`; a live id is held.
        let rv = unsafe {
            sink.place_window(mt, p.src_w, p.src_h, p.dst_x, p.dst_y, p.dst_w, p.dst_h)
        };
        rv
    }

    fn release(&mut self, mt: &MainThread) {
        if self.id.take().is_some() {
            let sink = crate::tv::sink::installed();
            // SAFETY: destroy after the confirmed bus release, under the token.
            unsafe { sink.destroy_window(mt) };
        }
    }

    fn window_id(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_falls_back_to_the_canvas_and_follows_the_coded_size() {
        assert_eq!(
            placement(None),
            Placement {
                src_w: 1920,
                src_h: 1080,
                dst_x: 0,
                dst_y: 0,
                dst_w: 1920,
                dst_h: 1080
            }
        );
        assert_eq!(placement(Some((3840, 1608))).src_w, 3840);
        assert_eq!(placement(Some((3840, 1608))).src_h, 1608);
        assert_eq!(placement(Some((16384, 8640))).src_w, MAX_CODED.0 as i32);
        assert_eq!(placement(Some((16384, 8640))).src_h, MAX_CODED.1 as i32);
        assert_eq!(placement(Some((0, 720))), placement(None));
        assert_eq!(placement(Some((1280, 0))), placement(None));
    }

    struct FakeWindow {
        id: Option<String>,
        placed: Vec<Placement>,
        released: bool,
    }

    impl ExportedWindow for FakeWindow {
        fn create(&mut self, _mt: &MainThread) -> Option<String> {
            self.id = Some("win-fake".into());
            self.id.clone()
        }
        fn place(&mut self, _mt: &MainThread, coded: Option<(u32, u32)>) -> i32 {
            self.placed.push(placement(coded));
            1
        }
        fn release(&mut self, _mt: &MainThread) {
            self.id = None;
            self.released = true;
        }
        fn window_id(&self) -> Option<&str> {
            self.id.as_deref()
        }
    }

    #[test]
    fn a_fake_window_round_trips_create_place_release() {
        // SAFETY: test-only token, the same pattern `player/mod.rs`'s own tests use; the
        // fake ignores it and no sink is reached.
        let mt = unsafe { MainThread::assume() };
        let mut window = FakeWindow {
            id: None,
            placed: Vec::new(),
            released: false,
        };
        assert_eq!(window.create(&mt).as_deref(), Some("win-fake"));
        assert_eq!(window.place(&mt, Some((1920, 1040))), 1);
        assert_eq!(window.placed[0].src_h, 1040);
        window.release(&mt);
        assert!(window.released);
        assert!(window.window_id().is_none());
    }

    #[test]
    fn the_sink_window_is_absent_without_a_port() {
        // SAFETY: test-only token as above. With no port installed the sink is the
        // refusing no-sink, whose create answers null — a host binary must say "no
        // window", not invent an id.
        let mt = unsafe { MainThread::assume() };
        let mut window = SinkExportedWindow::new();
        assert_eq!(window.create(&mt), None);
        assert_eq!(window.place(&mt, None), 0);
        window.release(&mt);
    }
}
