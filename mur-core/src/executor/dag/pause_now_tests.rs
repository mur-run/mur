//! #2492: a graceful `pause` must not cancel a member turn in flight;
//! `pause --now` (and every other halt) must.

use super::stop::{halt_reason, interrupt_requested, watch_signal};
use super::*;

fn opts_with(reason: Option<HaltReason>) -> DagExecOptions<'static> {
    DagExecOptions {
        halt: Some(Arc::new(move || reason.clone())),
        ..DagExecOptions::default()
    }
}

#[test]
fn a_graceful_pause_does_not_trip_the_in_flight_watch() {
    let opts = opts_with(Some(HaltReason::Pause));
    // The run still halts between steps...
    assert_eq!(halt_reason(&opts), Some(HaltReason::Pause));
    // ...but the signal a delegate polls to cancel its turn stays quiet.
    let watch = watch_signal(&opts).expect("a halt signal is wired");
    assert!(!watch(), "graceful pause must let the turn finish");
    assert!(!interrupt_requested(&opts));
}

#[test]
fn pause_now_and_every_other_halt_trip_the_in_flight_watch() {
    for reason in [
        HaltReason::PauseNow,
        HaltReason::Stop,
        HaltReason::Cancel,
        HaltReason::Limit("cost_usd".into()),
    ] {
        let opts = opts_with(Some(reason.clone()));
        let watch = watch_signal(&opts).expect("a halt signal is wired");
        assert!(watch(), "{reason:?} must cancel the turn in flight");
        assert!(interrupt_requested(&opts), "{reason:?}");
    }
}

#[test]
fn no_halt_leaves_the_watch_quiet() {
    let opts = opts_with(None);
    let watch = watch_signal(&opts).expect("a halt signal is wired");
    assert!(!watch());
    assert!(!interrupt_requested(&opts));
}

#[test]
fn a_plain_stop_signal_still_trips_the_watch() {
    let opts = DagExecOptions {
        stop: Some(Arc::new(|| true)),
        halt: Some(Arc::new(|| Some(HaltReason::Pause))),
        ..DagExecOptions::default()
    };
    assert!(watch_signal(&opts).expect("wired")());
}

#[test]
fn only_the_graceful_pause_spares_the_turn() {
    assert!(!HaltReason::Pause.interrupts_turn());
    assert!(HaltReason::PauseNow.interrupts_turn());
    assert!(HaltReason::Pause.is_pause());
    assert!(HaltReason::PauseNow.is_pause());
    assert!(!HaltReason::Stop.is_pause());
}
