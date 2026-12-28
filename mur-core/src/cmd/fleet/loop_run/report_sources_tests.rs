//! A report whose numbered citations point nowhere must not end the run, and
//! a run with its own goal must not be planned from an earlier run's trouble.

use super::synth::compose_report;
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
        Ok((text.to_string(), usage))
    };
    let (text, usage) = compose_report(
        &mut ask,
        "goal",
        MARKER,
        "the evidence",
        10,
        may_repair,
        bill,
    )
    .unwrap();
    (text, usage.total(), prompts)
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
