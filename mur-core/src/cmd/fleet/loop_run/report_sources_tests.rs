//! A report whose numbered citations point nowhere must not end the run, and
//! a run with its own goal must not be planned from an earlier run's trouble.

use super::guarded_steps::{RejectedReports, gives_up_on_sources};
use super::synth::{Reply, Synthesis, compose_report};
use super::*;
use crate::executor::dag::TokenUsage;

const MARKER: &str = "RESEARCH_COMPLETE";
const UNSOURCED: &str = "Turso is a rewrite. [1] libSQL is a fork. [2]";
const SOURCED: &str = "Turso is a rewrite. [1]\n\nSources:\n[1] https://a.example";

fn event(seq: u64, text: &str) -> ChannelEvent {
    ChannelEvent {
        seq,
        ts: chrono::Utc::now(),
        actor: ChannelActor::Agent { id: "w".into() },
        kind: mur_common::channel::EventKind::Message,
        payload: serde_json::json!({ "text": text }),
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    }
}

/// Run `compose_report` over scripted replies; returns the text, the tokens
/// billed, and the prompts sent.
fn compose(replies: &[&str], may_repair: bool) -> (String, u64, Vec<String>) {
    let billed = std::cell::Cell::new(0);
    let bill = |u: &TokenUsage| billed.set(billed.get() + u.total());
    let (text, tokens, prompts) = compose_billed(replies, &|| may_repair, &bill);
    assert_eq!(billed.get(), tokens, "every turn is billed exactly once");
    (text, tokens, prompts)
}

fn compose_billed(
    replies: &[&str],
    may_repair: &dyn Fn() -> bool,
    bill: &dyn Fn(&TokenUsage),
) -> (String, u64, Vec<String>) {
    let (text, synthesis, prompts) = synthesize(replies, may_repair, bill);
    (text, synthesis.usage.total(), prompts)
}

fn synthesize(
    replies: &[&str],
    may_repair: &dyn Fn() -> bool,
    bill: &dyn Fn(&TokenUsage),
) -> (String, Synthesis, Vec<String>) {
    let mut prompts = Vec::new();
    let mut left = replies.iter();
    let mut ask = |p: &str| {
        prompts.push(p.to_string());
        let text = left.next().ok_or_else(|| anyhow::anyhow!("router down"))?;
        let usage = TokenUsage {
            input: 10,
            output: 1,
            ..Default::default()
        };
        Ok((Reply::Whole(text.to_string()), usage))
    };
    let (text, synthesis) = compose_report(
        &mut ask,
        "goal",
        MARKER,
        "the evidence",
        10,
        may_repair,
        bill,
    )
    .unwrap();
    (text, synthesis, prompts)
}

fn converges(text: &str) -> bool {
    channel_has_marker(&[event(1, text)], MARKER, 0)
}

#[test]
fn a_sourced_report_converges_in_one_turn() {
    let (text, tokens, prompts) = compose(&[SOURCED], true);
    assert!(converges(&text), "{text}");
    assert_eq!((tokens, prompts.len()), (11, 1));
}

#[test]
fn an_unsourced_report_is_sent_back_once_and_both_turns_are_billed() {
    let (text, tokens, prompts) = compose(&[UNSOURCED, SOURCED], true);
    assert!(converges(&text), "{text}");
    assert!(text.contains("https://a.example"));
    assert_eq!((tokens, prompts.len()), (22, 2));
    let repair = &prompts[1];
    assert!(repair.contains("[1], [2]"), "{repair}");
    assert!(repair.contains(UNSOURCED) && repair.contains("the evidence"));
}

#[test]
fn a_report_still_unsourced_after_the_repair_does_not_converge() {
    let (text, tokens, prompts) = compose(&[UNSOURCED, UNSOURCED, SOURCED], true);
    assert!(!converges(&text), "{text}");
    assert!(!text.contains(MARKER));
    assert_eq!((tokens, prompts.len()), (22, 2));
}

#[test]
fn a_failed_or_empty_repair_keeps_the_first_report_and_its_bill() {
    let (text, tokens, _) = compose(&[UNSOURCED], true);
    assert_eq!((text.as_str(), tokens), (UNSOURCED, 11));
    let (text, tokens, _) = compose(&[UNSOURCED, "ok"], true);
    assert_eq!((text.as_str(), tokens), (UNSOURCED, 22));
}

/// A turn that failed or was cancelled left no report and one that was cut
/// short left part of one, so neither may carry the marker, however low the
/// fleet sets the length it asks for and even if the model wrote it. As a
/// repair, both keep the first report. Nor may one that stopped for an unknown
/// reason, which is not counted as cut off either. Every turn is billed.
#[test]
fn a_failed_or_cut_off_turn_does_not_converge_and_is_still_billed() {
    let usage = || TokenUsage {
        input: 10,
        output: 1,
        ..Default::default()
    };
    let whole = |text: &str| Reply::Whole(text.to_string());
    let cut = |text: &str| Reply::Cut(text.to_string());
    let signed = format!("{SOURCED}\n{MARKER}");
    let unclear = || Reply::Unclear(signed.clone());
    // (the turns' replies, the recorded text, its missing sources, the bill)
    let cases = [
        (vec![Reply::Failed], "", vec![], 11),
        (vec![cut("")], "", vec![], 11),
        (vec![cut(SOURCED)], SOURCED, vec![], 11),
        (vec![cut(&signed)], SOURCED, vec![], 11),
        (vec![unclear()], SOURCED, vec![], 11),
        (vec![whole(UNSOURCED), unclear()], UNSOURCED, vec![1, 2], 22),
        // Not worth a second turn: the whole report has to be written again.
        (vec![cut(UNSOURCED)], UNSOURCED, vec![], 11),
        (
            vec![whole(UNSOURCED), Reply::Failed],
            UNSOURCED,
            vec![1, 2],
            22,
        ),
        (
            vec![whole(UNSOURCED), cut(&signed)],
            UNSOURCED,
            vec![1, 2],
            22,
        ),
    ];
    for (turns, report, missing, tokens) in cases {
        let what = format!("{turns:?}");
        let judged = match &turns[0] {
            Reply::Cut(_) => (true, false),
            Reply::Unclear(_) | Reply::Failed => (false, true),
            Reply::Whole(_) => (false, false),
        };
        let billed = std::cell::Cell::new(0);
        let mut turns = turns.into_iter();
        let (text, synthesis) = compose_report(
            &mut |_| Ok((turns.next().unwrap(), usage())),
            "goal",
            MARKER,
            "the evidence",
            0,
            &|| true,
            &|u| billed.set(billed.get() + u.total()),
        )
        .unwrap();
        assert!(!converges(&text), "{what}");
        assert_eq!((synthesis.cut, synthesis.unjudged), judged, "{what}");
        assert_eq!(
            (text.as_str(), synthesis.missing),
            (report, missing),
            "{what}"
        );
        let bill = (synthesis.usage.total(), billed.get());
        assert_eq!(bill, (tokens, tokens), "{what}");
    }
}

/// A router that cannot be reached wrote no report either, so the turn must not
/// look like one whose report was whole. A run that asks for none has no
/// failure to report.
#[test]
fn a_router_that_cannot_be_reached_is_a_failed_synthesis() {
    let home = tempfile::tempdir().unwrap();
    let meter = crate::cmd::fleet::oneshot_budget::OneShotBudget::new(
        1.0,
        1.0,
        "r".into(),
        Default::default(),
        Default::default(),
    );
    for (done_when, unjudged) in [(format!("marker:{MARKER}"), true), (String::new(), false)] {
        let fleet: mur_common::fleet::Fleet = serde_yaml_ng::from_str(&format!(
            "name: dr\ngoal: g\nrouter: r\nmembers: [w]\nchannel_id: fleet-dr\nloop:\n  done_when: '{done_when}'\n"
        ))
        .unwrap();
        let turn = super::guarded_steps::synthesis_turn(home.path(), "dr", &fleet, "g", "", &meter);
        assert_eq!(
            (turn.unjudged, turn.cut),
            (unjudged, false),
            "{done_when:?}"
        );
        assert_eq!(turn.usage.total(), 0);
    }
}

#[test]
fn a_stopped_run_buys_no_repair_turn() {
    let (text, _, prompts) = compose(&[UNSOURCED, SOURCED], false);
    assert!(!converges(&text));
    assert_eq!(prompts.len(), 1);
}

/// The first synthesis turn can be the one that reaches the cap.
#[test]
fn a_synthesis_that_reaches_the_cost_cap_buys_no_repair_turn() {
    let run = |cap: f64| {
        // 11 tokens a turn at $1 per 1k: $0.011.
        let meter = crate::cmd::fleet::oneshot_budget::OneShotBudget::new(
            cap,
            1.0,
            "router".into(),
            Default::default(),
            Default::default(),
        );
        let (text, _, prompts) =
            compose_billed(&[UNSOURCED, SOURCED], &|| !meter.tripped(), &|u| {
                meter.record_router(u);
            });
        (converges(&text), prompts.len(), meter.spent_usd())
    };
    let (converged, turns, spent) = run(0.01);
    assert_eq!((converged, turns), (false, 1));
    assert!((spent - 0.011).abs() < 1e-9, "{spent}");
    let (converged, turns, spent) = run(1.0);
    assert_eq!((converged, turns), (true, 2));
    assert!((spent - 0.022).abs() < 1e-9, "{spent}");
}

/// A worker can write the marker itself, past the synthesis check.
#[test]
fn a_members_marker_on_an_unsourced_report_does_not_converge() {
    assert!(!converges(&format!("{UNSOURCED}\n{MARKER}")));
    assert!(converges(&format!("{SOURCED}\n{MARKER}")));
    assert!(converges(MARKER));
}

#[test]
fn a_run_with_its_own_goal_sees_only_its_own_events() {
    let evs = [event(1, "search is blocked"), event(2, "new finding")];
    let seqs = |own| -> Vec<u64> { run_events(&evs, 1, own).iter().map(|e| e.seq).collect() };
    assert_eq!(seqs(true), [2]);
    assert_eq!(seqs(false), [1, 2], "a standing goal continues its history");
    assert!(run_events(&evs, 2, true).is_empty());
}

#[test]
fn a_repair_that_lists_no_more_sources_does_not_replace_the_report() {
    let worse = format!("Other text. [1] More. [2] Again. [3]\n{MARKER}");
    let (text, _, prompts) = compose(&[&format!("{UNSOURCED}\n{MARKER}"), &worse], true);
    assert_eq!(prompts.len(), 2);
    assert_eq!(text.trim(), UNSOURCED);
}

fn fleet_with_bound(bound: Option<u32>) -> Fleet {
    let bound = bound.map_or(String::new(), |n| format!("  max_unsourced_reports: {n}\n"));
    serde_yaml_ng::from_str(&format!(
        "name: dr\ngoal: g\nmembers: [w]\nchannel_id: fleet-dr\nloop:\n  trigger: manual\n  done_when: marker:RESEARCH_COMPLETE\n{bound}"
    ))
    .unwrap()
}

/// The iteration at which a run whose every report is `reply` gives up.
fn gives_up_at(bound: Option<u32>, reply: &str) -> Option<u32> {
    let fleet = fleet_with_bound(bound);
    let mut reports = RejectedReports::default();
    (1..=10).find(|_| {
        let (_, synthesis, _) = synthesize(&[reply, reply], &|| true, &|_| {});
        gives_up_on_sources(&fleet, &synthesis.missing, &mut reports)
    })
}

#[test]
fn giving_up_keeps_the_last_reports_unresolved_citations() {
    let fleet = fleet_with_bound(Some(2));
    let mut reports = RejectedReports::default();
    assert!(!gives_up_on_sources(&fleet, &[1, 2], &mut reports));
    assert!(!gives_up_on_sources(&fleet, &[], &mut reports));
    assert!(gives_up_on_sources(&fleet, &[2], &mut reports));
    assert_eq!(reports.missing, [2]);
}

/// A run the Hub or the daemon started has no terminal, so the stop event is
/// the only place that can say which citations are unresolved.
#[test]
fn the_stop_event_names_the_unresolved_citations() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    crate::channel_writer::plant_writer_identity(home);
    crate::channel_writer::plant_identity_for(home, "w");
    let fleet = fleet_with_bound(None);
    let svc = mur_channel::ChannelService::open(home).unwrap();
    svc.create_for_fleet(
        &fleet.name,
        "w",
        &fleet.members,
        mur_channel::service::ChannelOwner::Legacy,
    )
    .unwrap();
    let stop = LoopStop::Unsourced;
    pause::emit_stop_event(&svc, home, &fleet, stop, 2, 0.0, "run-1", &[2, 15]);
    let ev = svc.load_events(&fleet.channel_id).unwrap().pop().unwrap();
    let remedy = ev.payload["remedy"].as_str().unwrap();
    assert!(remedy.contains("[2], [15]"), "{remedy}");
    assert!(remedy.contains("max_unsourced_reports"), "{remedy}");
}

/// #3258: a citation check that is wrong every time must not run to the cap.
#[test]
fn a_persistent_false_positive_ends_the_run_at_the_bound() {
    for report in [
        "They write \"as shown in [15]\". [1]\n\n[1] https://a.example",
        "It lies in [5, 12]. [1]\n\n[1] https://a.example",
    ] {
        assert_eq!(gives_up_at(None, report), Some(2), "{report}");
        assert_eq!(gives_up_at(Some(1), report), Some(1), "{report}");
        assert_eq!(gives_up_at(Some(0), report), None, "0 removes the bound");
    }
}

#[test]
fn only_a_report_missing_nothing_but_sources_counts_toward_the_bound() {
    assert_eq!(gives_up_at(Some(1), SOURCED), None);
    assert_eq!(gives_up_at(Some(1), "thin [1]"), None, "too short to count");
}

#[test]
fn the_unresolved_citations_are_the_ones_the_kept_report_lacks() {
    let partly = "Turso is a rewrite. [1] A fork. [2]\n\n[1] https://a.example";
    let (text, synthesis, _) = synthesize(&[UNSOURCED, partly], &|| true, &|_| {});
    assert_eq!(text, partly);
    assert_eq!(synthesis.missing, [2]);
}

#[test]
fn giving_up_on_sources_is_not_recorded_as_done() {
    use crate::run_status::State;
    let stop = LoopStop::Unsourced;
    assert_eq!(loop_terminal_state(stop), State::Failed);
    assert_eq!(terminal_state_for(stop), "failed");
    assert_eq!(outcome_label(stop), "unsourced");
    assert_eq!(
        super::super::progress::state_for_outcome("unsourced"),
        "failed"
    );
    assert_eq!(calibration_stop_reason(stop), None);
    assert!(
        stop_remedy(stop, "dr")
            .unwrap()
            .contains("max_unsourced_reports")
    );
}
