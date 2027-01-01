//! Who said it: the router's DONE is judged by the router's own words, not by
//! the settlement card the runtime puts under them. And a report that is cut
//! off every time ends the run instead of repeating the work.

use super::guarded_steps::{RejectedReports, gives_up_on_report};
use super::synth::{Reply, Synthesis, says_done};
use super::*;
use mur_agent_runtime::turn_ledger::{Action, Outcome, TurnLedger, UNVERIFIED_ROW, render};

/// A ledger as the runtime settles a turn that ran `outcomes`.
fn ledger(outcomes: Vec<Outcome>) -> TurnLedger {
    let action = |outcome| Action {
        tool: "bash".into(),
        target: "cat notes".into(),
        outcome,
        excerpt: None,
    };
    TurnLedger {
        actions: outcomes.into_iter().map(action).collect(),
        ..Default::default()
    }
}

fn done(text: &str, ledger: &TurnLedger) -> bool {
    says_done(&Reply::Whole(text.to_string()), Some(ledger))
}

#[test]
fn the_runtimes_card_does_not_take_the_routers_done_back() {
    let unchecked = TurnLedger {
        claims_external_state: true,
        ..Default::default()
    };
    assert!(
        UNVERIFIED_ROW.contains(" not "),
        "fixture: {UNVERIFIED_ROW}"
    );
    let failed_read = ledger(vec![Outcome::Failed("file not found".into())]);
    for l in [&unchecked, &failed_read] {
        let card = render(l);
        assert!(done(&format!("DONE\n\nPR #1402 is merged.{card}"), l));
        // The router's own words still do.
        for said in ["DONE\n\nPR #1402 is not merged.", "CONTINUE", ""] {
            assert!(!done(&format!("{said}{card}"), l), "{said:?}");
        }
        // So does anything that is not exactly this turn's card.
        for text in [
            format!("DONE{card}\nStep 2 is not finished."),
            format!("DONE{card}{card}"),
            format!("DONE{}", card.replace("settlement", "summary")),
        ] {
            assert!(!done(&text, l), "{text}");
        }
        let reply = Reply::Whole(format!("DONE{card}"));
        assert!(!says_done(&reply, None), "no ledger to check the card by");
    }
}

/// These do not depend on how the card words it, or on there being one.
#[test]
fn work_the_ledger_says_is_unfinished_keeps_the_loop_going() {
    let running = ledger(vec![Outcome::Running("j-1".into())]);
    let edits_kept = TurnLedger {
        track_kept: Some("/tmp/track".into()),
        ..Default::default()
    };
    for l in [&running, &edits_kept] {
        assert!(!done("DONE", l));
        assert!(!done(&format!("DONE{}", render(l)), l));
    }
    assert!(done("DONE", &TurnLedger::default()));
}

#[test]
fn only_reports_cut_off_in_a_row_end_the_run() {
    let fleet: Fleet = serde_yaml_ng::from_str(
        "name: dr\ngoal: g\nmembers: [w]\nchannel_id: fleet-dr\nloop:\n  trigger: manual\n  done_when: marker:X\n",
    )
    .unwrap();
    let mut reports = RejectedReports::default();
    let mut next = |cut| {
        let synthesis = Synthesis {
            cut,
            ..Default::default()
        };
        gives_up_on_report(&fleet, &synthesis, &mut reports)
    };
    assert_eq!(next(true), None);
    assert_eq!(next(false), None);
    assert_eq!(next(true), None);
    assert_eq!(next(true), Some(LoopStop::ReportCutOff));
}

#[test]
fn a_report_that_stays_cut_off_is_not_recorded_as_done() {
    use crate::run_status::State;
    let stop = LoopStop::ReportCutOff;
    assert_eq!(loop_terminal_state(stop), State::Failed);
    assert_eq!(terminal_state_for(stop), "failed");
    let state = super::super::progress::state_for_outcome(outcome_label(stop));
    assert_eq!(state, "failed");
    assert_eq!(calibration_stop_reason(stop), None);
    assert!(stop_remedy(stop, "dr").unwrap().contains("max_tokens"));
}
