//! `mur fleet stop` while a pause is in progress, at the loop level (#2948
//! review). The executor tests stop `execute_dag` by writing `.stopped`
//! directly against a member that always honors the cancel; these drive the
//! whole `run_guarded` loop through the real `cmd_fleet_stop`, under both
//! pause modes, against a member that accepts, refuses, or ignores the
//! cancel. Whatever the member does, the kill-switch must end the run in
//! bounded time, release the run lock, and leave nothing a resume could pick
//! up. A member that refused or ignored the cancel makes the run end
//! `Failed`, not `Stopped`: its turn may still be running (#2503, #2590).
//!
//! A child of `cancel_tests`, so it shares that file's socket fixture.

use super::*;
use crate::cmd::fleet::pause::{PauseMode, write_pause_sentinel};

/// Upper bound on the whole run, measured end-to-end from run start (not
/// from the moment the stop lands). Covers one halt poll,
/// the cancel dial, and the late-usage probe after a refused or dropped
/// cancel — not the member's held turn, which a stop must never wait out.
const STOP_BOUND: std::time::Duration = std::time::Duration::from_secs(60);

/// How long the stop waits, after the graceful pause landed, for the halt
/// signal to be polled. Ordering on observed polls, not on a timer.
const POLL_CEILING: std::time::Duration = std::time::Duration::from_secs(15);

/// Independent deadline on the `run_guarded` await. The worker's fallback
/// stop can be written without the executor ever observing it, and then no
/// assertion after the await could fire: this turns that hang into a
/// failure. A hang backstop only, longer than `STOP_BOUND` so it never
/// preempts a run that would pass the end-to-end `STOP_BOUND` assertion.
const RUN_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(POLL_CEILING.as_secs() + STOP_BOUND.as_secs());

/// How the fake member answers the `tasks/cancel` the stop sends.
#[derive(Debug, Clone, Copy)]
enum OnCancel {
    Accept,
    Refuse,
    Ignore,
}

impl OnCancel {
    /// How the run must end. A member that refused or never answered the
    /// cancel may still be running its turn, so the run is not a clean stop:
    /// it fails (#2503, #2590). Either way it ends, and never as a pause.
    fn expected(self) -> (LoopStop, crate::run_status::State) {
        use crate::run_status::State;
        match self {
            OnCancel::Accept => (LoopStop::Stopped, State::Stopped),
            OnCancel::Refuse | OnCancel::Ignore => (LoopStop::IterationFailed, State::Failed),
        }
    }
}

fn stop_fleet(home: &Path) {
    crate::cmd::fleet::control::cmd_fleet_stop(home, "dev").expect("mur fleet stop");
}

fn member_for(on_cancel: OnCancel, now: bool) -> Member {
    Member {
        hold_turn: Some(0),
        refuse_cancel: matches!(on_cancel, OnCancel::Refuse),
        ignore_cancel: matches!(on_cancel, OnCancel::Ignore),
        // Under `--now` the pause itself sends the cancel; the stop lands
        // from inside it, before the run has recorded the pause.
        on_cancel: now.then_some(stop_fleet as fn(&Path)),
        ..Member::default()
    }
}

async fn stop_during_pause(now: bool, on_cancel: OnCancel) {
    let case = format!("now={now} member={on_cancel:?}");
    let _env = quiet_env();
    let stop_issued = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let issued = stop_issued.clone();
    // Set when the halt signal was never polled within `POLL_CEILING`. The
    // stop is still sent so the run ends, and the test then fails on this
    // flag instead of hanging or passing on a stop that was not ordered.
    let poll_timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timed_out = poll_timed_out.clone();
    let mode = PauseMode::from_now(now);
    let (_tmp, home, _turns) = fixture_with(
        move |n, home| {
            if n != 0 {
                return;
            }
            write_pause_sentinel(home, "dev", RUN, mode).expect("pause sentinel");
            if now {
                issued.store(true, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            // Graceful: the pause sends no cancel, so the stop is what
            // interrupts the held turn. It lands only once the halt signal
            // was polled twice after the pause, so the run was certainly
            // waiting the turn out under the graceful pause.
            let (home, issued, timed_out) = (home.to_path_buf(), issued.clone(), timed_out.clone());
            let before = control::poll_count::get(&home);
            std::thread::spawn(move || {
                let give_up = std::time::Instant::now() + POLL_CEILING;
                while control::poll_count::get(&home) < before + 2 {
                    if std::time::Instant::now() >= give_up {
                        timed_out.store(true, std::sync::atomic::Ordering::SeqCst);
                        stop_fleet(&home);
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                issued.store(true, std::sync::atomic::Ordering::SeqCst);
                stop_fleet(&home);
            });
        },
        |_| false,
        member_for(on_cancel, now),
    );
    let only = jobs::enqueue_job(&home, "dev", "only", "cli").unwrap();

    let started = std::time::Instant::now();
    let run = run_guarded(&home, "dev", None, None, None, Some(RUN.into()), None, None);
    let (stop, _, _) = tokio::time::timeout(RUN_DEADLINE, run)
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{case}: the run did not end within {RUN_DEADLINE:?} \
                 (stop issued: {}, halt poll timed out: {})",
                stop_issued.load(std::sync::atomic::Ordering::SeqCst),
                poll_timed_out.load(std::sync::atomic::Ordering::SeqCst),
            )
        })
        .unwrap_or_else(|e| panic!("{case}: {e:#}"));
    let took = started.elapsed();

    assert_member_ok(&home);
    assert!(
        !poll_timed_out.load(std::sync::atomic::Ordering::SeqCst),
        "{case}: the halt signal was not polled twice within {POLL_CEILING:?} of the graceful pause"
    );
    assert!(
        stop_issued.load(std::sync::atomic::Ordering::SeqCst),
        "{case}: the stop must have been issued during the pause"
    );
    let (want_stop, want_state) = on_cancel.expected();
    assert_eq!(stop, want_stop, "{case}");
    assert!(took < STOP_BOUND, "{case}: the run took {took:?} to stop");
    drop(
        super::super::run_lock::acquire(&home, "dev")
            .unwrap_or_else(|e| panic!("{case}: the run lock must be free: {e:#}")),
    );
    assert!(
        checkpoint::load(&home, "dev", RUN).unwrap().is_none(),
        "{case}: a stopped run must leave no checkpoint to resume"
    );
    let rec = crate::run_status::store::load(&home, RUN)
        .unwrap()
        .unwrap_or_else(|| panic!("{case}: the run has a record"));
    assert_eq!(rec.state, want_state, "{case}");
    assert_ne!(
        job(&home, &only.id).status,
        mur_common::fleet::JobStatus::Queued,
        "{case}: the job was claimed"
    );
}

#[tokio::test]
async fn stop_during_a_graceful_pause_ends_the_run_whatever_the_member_does() {
    if !sockets_enabled() {
        return;
    }
    for m in [OnCancel::Accept, OnCancel::Refuse, OnCancel::Ignore] {
        stop_during_pause(false, m).await;
    }
}

#[tokio::test]
async fn stop_during_a_pause_now_ends_the_run_whatever_the_member_does() {
    if !sockets_enabled() {
        return;
    }
    for m in [OnCancel::Accept, OnCancel::Refuse, OnCancel::Ignore] {
        stop_during_pause(true, m).await;
    }
}
