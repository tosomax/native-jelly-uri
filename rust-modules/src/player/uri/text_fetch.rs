//! Embedded TEXT subtitles (SRT/ASS) inside a URI (TV-player) play, fetched
//! OFF the frame thread and installed by the pump when the worker lands —
//! the text twin of `player::uri::pgs`'s pending fetch.
//!
//! The server endpoint for an embedded text track
//! (`/Videos/{item}/{source}/Subtitles/{index}/0/Stream.{srt,ass}`) can take
//! seconds on a first extraction (measured on device: >25 s against one
//! 74 GB file while `/System/Info/Public` answered in 2 ms). Fetching it on
//! the frame thread froze the UI for the whole HTTP timeout before the play
//! even began; fetching it inside the pump did the same mid-play. So the
//! worker here owns the whole slow half — HTTP fetch plus the
//! charset/ASS-retention/SRT-conversion decode
//! (`sidecar::decode_fetched`) — and sends one decoded file (or `None` for
//! any fetch/decode failure) through a channel. [`poll_pending`] runs on the
//! pump thread and only publishes the result (`sidecar::install_decoded`)
//! when it still belongs to the current pick.
//!
//! Lifetime: ONE global pending slot, keyed by its full [`TextIdentity`]
//! (server/item/source/stream/sid/key/codec — a superseded pick or a new
//! item reusing a sid can never install over the current one). Starting a
//! fetch replaces the slot, so at most one fetch is ever pending from the
//! lane's point of view (a superseded worker keeps running until its
//! bounded fetch ends, but its receiver is gone). Off, a sidecar pick,
//! teardown and session resets cancel the slot without installing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Which track a pending fetch belongs to, in full: the serving server, the
/// item and media source the endpoint names, the Jellyfin stream index, the
/// route's stream id, and the planned server key + codec the fetch/install
/// ride. The poll compares all of it, so a late result for a superseded
/// pick can never install over the current one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextIdentity {
    pub server: crate::catalog::ServerId,
    pub item: String,
    pub media_source: String,
    pub stream_index: i64,
    pub sid: i64,
    pub key: String,
    pub codec: String,
}

/// One in-flight text fetch (pre-play or hot-switch), running on its worker:
/// the worker sends the decoded file (or `None` for any fetch/decode
/// failure) exactly once. Kept in this module's single pending slot — never
/// in the URI glue — because the pre-play fetch starts before any session
/// (and therefore any glue) exists; `start_pending` replaces the slot.
pub(crate) struct PendingFetch {
    epoch: u64,
    identity: TextIdentity,
    rx: std::sync::mpsc::Receiver<Option<crate::player::sidecar::DecodedFetch>>,
}

static PENDING: Mutex<Option<PendingFetch>> = Mutex::new(None);
static PENDING_EPOCH: AtomicU64 = AtomicU64::new(0);

fn lock_pending() -> std::sync::MutexGuard<'static, Option<PendingFetch>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a text fetch is currently in flight.
pub(crate) fn has_pending() -> bool {
    lock_pending().is_some()
}

/// Start the (single) pending fetch for `identity` on a detached worker:
/// HTTP fetch + decode off the calling thread; installation happens in
/// [`poll_pending`] on the pump thread. Replaces any previous pending fetch
/// (its receiver is dropped, so its result can never install). `false` only
/// when the worker could not be spawned.
pub(crate) fn start_pending<F: Fn(&str, &str) -> Option<Vec<u8>> + Send + 'static>(
    fetch: F,
    identity: TextIdentity,
) -> bool {
    let epoch = PENDING_EPOCH.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let (tx, rx) = std::sync::mpsc::channel();
    let worker_identity = identity.clone();
    let spawned = nj_base::task::spawn("uri-text-fetch", move || {
        let message = fetch(&worker_identity.key, &worker_identity.codec)
            .filter(|b| !b.is_empty())
            .and_then(|bytes| {
                crate::player::sidecar::decode_fetched(&worker_identity.codec, bytes)
            });
        let _ = tx.send(message);
    });
    if spawned.is_none() {
        return false;
    }
    *lock_pending() = Some(PendingFetch {
        epoch,
        identity,
        rx,
    });
    true
}

/// Cancel the pending fetch, if any: its receiver is dropped (the worker's
/// send then fails silently) and its epoch is superseded.
pub(crate) fn cancel_pending() {
    if lock_pending().take().is_some() {
        PENDING_EPOCH.fetch_add(1, Ordering::Relaxed);
    }
}

/// What one poll of the pending fetch decided.
pub(crate) enum PendingPoll {
    /// Installed the decoded file for `current`.
    Installed,
    /// The fetch for `current` failed (fetch or decode): decline once.
    Failed,
    /// Still fetching for `current`.
    StillPending,
    /// No fetch applies to `current` (none pending, or a superseded one).
    None_,
}

/// Poll the pending fetch once for the pick `current` (the full identity, or
/// `None` when the pick has no carried facts / is Off / is not a text-plan
/// pick): installs on this thread when the worker landed for exactly this
/// pick, reports failure once, or drops a superseded result.
pub(crate) fn poll_pending(current: Option<&TextIdentity>) -> PendingPoll {
    let Some(pending) = lock_pending().take() else {
        return PendingPoll::None_;
    };
    let still_current = pending.epoch == PENDING_EPOCH.load(Ordering::Relaxed)
        && current == Some(&pending.identity);
    match pending.rx.try_recv() {
        Ok(message) => {
            PENDING_EPOCH.fetch_add(1, Ordering::Relaxed);
            if !still_current {
                return PendingPoll::None_;
            }
            match message {
                Some(decoded) => {
                    let installed = crate::player::sidecar::install_decoded(
                        pending.identity.server,
                        pending.identity.sid,
                        pending.identity.key.clone(),
                        pending.identity.codec.clone(),
                        decoded,
                    );
                    if installed {
                        PendingPoll::Installed
                    } else {
                        PendingPoll::Failed
                    }
                }
                None => PendingPoll::Failed,
            }
        }
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            PENDING_EPOCH.fetch_add(1, Ordering::Relaxed);
            if still_current {
                PendingPoll::Failed
            } else {
                PendingPoll::None_
            }
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => {
            if still_current {
                *lock_pending() = Some(pending);
                PendingPoll::StillPending
            } else {
                PENDING_EPOCH.fetch_add(1, Ordering::Relaxed);
                PendingPoll::None_
            }
        }
    }
}
