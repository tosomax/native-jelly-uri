//! Live executor for Settings preference effects. The bridge's controlled-IO guard must admit
//! the effect before this entrypoint: profile capture, thread admission and persistence all live
//! here, never in a screen constructor or step.
use crate::jf::preferences::{PreferenceError, PreferenceRequest};
use crate::screens::registry::{AccountPreferenceReply, PreferenceCmd};

pub(super) fn execute(command: PreferenceCmd) {
    match command {
        PreferenceCmd::Load { reply } => {
            let Some(request) = PreferenceRequest::capture() else {
                let _ = reply.send(AccountPreferenceReply {
                    request: None, outcome: Err(PreferenceError::Unavailable),
                });
                nj_machine::idle::invalidate();
                return;
            };
            // A refused spawn drops the reply sender. The screen reports its disconnected
            // receipt as retryable without claiming that an account call ran.
            nj_base::task::spawn_small("account preferences", move || {
                let outcome = request.load();
                let _ = reply.send(AccountPreferenceReply { request: Some(request), outcome });
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::Save { request, base, update, reply } => {
            nj_base::task::spawn_small("account preferences", move || {
                let outcome = request.save(&base, update);
                let _ = reply.send(AccountPreferenceReply { request: Some(request), outcome });
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::Quality { quality, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_default_quality(quality));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::Language { language, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::catalog::session::set_language(language));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::DirectPlay { mode, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_direct_play_mode(mode));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::NextEpisode { mode, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_next_episode_mode(mode));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::InstantDpadSeeking { value, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_instant_dpad_seeking(value));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::DtsPassthrough { value, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_dts_passthrough(value));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::UriEngine { value, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_uri_engine(value));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::DolbyVision { value, reply } => {
            // Capture the profile HERE, at the picker commit on the calling
            // thread, before the write queues: the storage worker may run it
            // after a profile switch, and a read inside the closure would
            // file this choice under the other profile — the same capture
            // `route::persist_subtitle_offset` makes on its caller.
            let user = crate::catalog::session::current_profile_key();
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_dv_policy(value, &user));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::TruehdPassthrough { value, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_truehd_passthrough(value));
                nj_machine::idle::invalidate();
            });
        }
        // A download and a root command (seconds): its own thread, never the storage worker.
        PreferenceCmd::HbrSupport { install, reply } => {
            let started = nj_base::task::spawn_small("hbr support", move || {
                let result = if install { crate::player::hbr_support::install() } else { crate::player::hbr_support::remove() };
                let _ = reply.send(result);
                nj_machine::idle::invalidate();
            });
            if !started { nj_base::eventlog::log("hbr: worker not started"); }
        }
        PreferenceCmd::EpisodeNavigation { value, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_episode_navigation(value));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::SkipInterval { interval, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_skip_interval(interval));
                nj_machine::idle::invalidate();
            });
        }
        PreferenceCmd::RootBack { choice, reply } => {
            let _ = nj_base::storage_worker::submit_retained(move || {
                let _ = reply.send(crate::route::set_root_back(choice));
                nj_machine::idle::invalidate();
            });
        }
        // The optimistic picks run HERE, on the main thread: the live value is published before
        // anything is persisted and the persistence rides the storage worker on its own
        // (`route::select_subtitle_size`), so there is no outer worker submission to republish.
        PreferenceCmd::SubtitleSize { size, reply } => crate::route::select_subtitle_size(size, Some(reply)),
        PreferenceCmd::SubtitlePosition { position, reply } => {
            crate::route::select_subtitle_position(position, Some(reply))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::session::DvPolicy;

    /// **M2: the Dolby Vision choice is filed under the profile that made it,
    /// even when the storage queue runs the write after a profile switch.**
    ///
    /// Mutants killed: (a) capturing `current_profile_key()` inside the
    /// submitted closure (or inside `route::set_dv_policy`) — with the worker
    /// held by the blocker below, that read happens after the switch to bob
    /// and files alice's choice under bob; (b) the setter ignoring its `user`
    /// argument and re-reading the active profile — same misfile. Either
    /// mutant fails the alice assertion (and the bob one) here, while passing
    /// every test that submits and drains under a single profile.
    #[test]
    fn a_queued_dv_choice_stays_under_the_profile_that_made_it() {
        let _g = nj_base::testlock::serial();
        nj_base::storage_worker::drain_for_test();
        let session = crate::catalog::session::TempSession::new("dv-policy-capture");
        crate::catalog::session::set_jellyfin_profile(None);
        session.watching("dv-cap-alice");

        // Occupy the storage worker so the preference write below cannot run
        // until the test lets it: the profile switch then provably happens
        // between the picker commit and the write's execution.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let _ = nj_base::storage_worker::submit(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx.recv().expect("the blocker reached the storage worker");

        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        execute(PreferenceCmd::DolbyVision { value: DvPolicy::TvPlayer, reply: reply_tx });

        // The switch the queued write must not follow.
        session.watching("dv-cap-bob");
        let _ = release_tx.send(());
        nj_base::storage_worker::drain_for_test();
        assert!(reply_rx.recv().expect("the choice reported its receipt"), "the choice persisted durably");

        session.watching("dv-cap-alice");
        assert_eq!(
            crate::route::dv_policy(),
            DvPolicy::TvPlayer,
            "alice's choice is filed under alice, the profile that made it"
        );
        session.watching("dv-cap-bob");
        assert_eq!(
            crate::route::dv_policy(),
            DvPolicy::AppPlayer,
            "bob never chose: the queued write did not land on him"
        );
        crate::catalog::session::set_jellyfin_profile(None);
    }
}
