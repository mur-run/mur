//! Who said it: the router's DONE is judged by the router's own words, not by
//! the settlement card the runtime puts under them. And a report that is cut
//! off every time ends the run instead of repeating the work.

use super::guarded_steps::{RejectedReports, gives_up_on_report};
use super::synth::{Reply, Synthesis, compose_report, judge, says_done, warn_if_done_not_taken};
use super::*;
use crate::cmd::fleet::save_warn::capture_warnings;
use mur_agent_runtime::turn_ledger::{Action, MIME, Outcome, TurnLedger, UNVERIFIED_ROW, render};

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
    let changed = TurnLedger {
        files_changed: Some(vec!["docs/why not.md".into()]),
        ..Default::default()
    };
    for l in [&unchecked, &changed] {
        let card = render(l);
        assert!(!is_converged(&format!("DONE{card}")), "fixture: {card}");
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
    // Named without a kept track: today's runtime sends both, but the format
    // does not require it.
    let edits_clash = TurnLedger {
        promote_conflicts: vec!["src/lib.rs".into()],
        ..Default::default()
    };
    let failed = ledger(vec![Outcome::Failed("exit 1".into()), Outcome::Ok]);
    let refused = ledger(vec![Outcome::Denied("read".into())]);
    for l in [&running, &edits_kept, &edits_clash, &failed, &refused] {
        assert!(!done("DONE", l));
        assert!(!done(&format!("DONE{}", render(l)), l));
    }
    for l in [TurnLedger::default(), ledger(vec![Outcome::Ok])] {
        assert!(done("DONE", &l));
    }
}

fn marker_fleet() -> Fleet {
    serde_yaml_ng::from_str(
        "name: dr\ngoal: g\nmembers: [w]\nchannel_id: fleet-dr\nloop:\n  trigger: manual\n  done_when: marker:X\n",
    )
    .unwrap()
}

#[test]
fn only_reports_cut_off_in_a_row_end_the_run() {
    let fleet = marker_fleet();
    let mut reports = RejectedReports::default();
    let mut next = |cut, unjudged| {
        let synthesis = Synthesis {
            cut,
            unjudged,
            ..Default::default()
        };
        gives_up_on_report(&fleet, &synthesis, &mut reports)
    };
    assert_eq!(next(true, false), None);
    assert_eq!(next(false, false), None);
    assert_eq!(next(true, false), None);
    // A turn that cannot be judged says nothing: the one before still counts.
    assert_eq!(next(false, true), None);
    assert_eq!(next(true, false), Some(LoopStop::ReportCutOff));
}

/// From the task as the runtime sends it. A stop reason this build does not
/// know is no cut, and leaves the count of cuts in a row as it was.
#[test]
fn a_stop_reason_this_build_cannot_read_is_not_a_cut() {
    let fleet = marker_fleet();
    let stops_after = |stops: &[&str]| {
        let mut reports = RejectedReports::default();
        stops.iter().position(|stop| {
            let mut data = serde_json::json!(TurnLedger::default());
            data["stop"] = serde_json::json!(stop);
            let task = serde_json::json!({ "messages": [{ "role": "agent", "parts": [
                { "kind": "data", "mimeType": MIME, "data": data },
            ]}]});
            let (text, synthesis) = compose_report(
                &mut |_| Ok((judge(&task, "A report.\nX".into()), Default::default())),
                "goal",
                "X",
                "evidence",
                0,
                &|| true,
                &|_| {},
            )
            .unwrap();
            assert_eq!(text, "A report.", "{stop}");
            gives_up_on_report(&fleet, &synthesis, &mut reports) == Some(LoopStop::ReportCutOff)
        })
    };
    let (new, cut) = ("completed_v2", "max_tokens");
    assert_eq!(stops_after(&[new, new, new]), None);
    assert_eq!(stops_after(&[cut, new, cut]), Some(2));
    assert_eq!(stops_after(&[cut, cut]), Some(1));
}

#[test]
fn a_done_that_does_not_end_the_run_says_why() {
    let logged = |reply: Reply, ledger: Option<&TurnLedger>| {
        assert!(!says_done(&reply, ledger), "{reply:?}");
        capture_warnings(|| warn_if_done_not_taken("dr", &reply, ledger)).1
    };
    let whole = |text: &str| Reply::Whole(text.to_string());
    let running = ledger(vec![Outcome::Running("j-1".into())]);
    let failed = ledger(vec![Outcome::Failed("exit 1".into())]);
    for (reply, ledger, why) in [
        (whole("DONE: all tests passed."), None, "not alone"),
        (whole("DONE\n\nStep 2 is not."), None, "took it back"),
        (whole("DONE"), Some(&running), "still running"),
        (whole("DONE"), Some(&failed), "a tool failed"),
        (Reply::Cut("DONE".into()), None, "cut off"),
        (Reply::Unclear("DONE".into()), None, "cannot read"),
        (Reply::Cut(String::new()), None, "cut off"),
    ] {
        let log = logged(reply, ledger);
        assert!(log.contains(why) && log.contains("dr"), "{why}: {log}");
    }
    // The router asked for these itself, or its failure is already logged.
    for reply in [whole("CONTINUE"), whole("Abandoned work"), Reply::Failed] {
        assert_eq!(logged(reply, None), "");
    }
    let long = logged(whole(&format!("DONE: {}", "é".repeat(5000))), None);
    assert!(long.len() < 1000, "{}", long.len());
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
