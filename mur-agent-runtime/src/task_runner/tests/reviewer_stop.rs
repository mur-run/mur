//! Pressing stop while MUR asks is a no from a person, so it puts the reviewer
//! off the conversation like any other deny (reviewer spec §4 rule 5).

use super::reviewer_wire::{INSIDE, Wire, bash, wire};
use crate::hitl::HitlDecision;
use crate::hitl::batch::{REVIEWER_ELIGIBLE_FIELD, REVIEWER_INELIGIBLE_FIELD};
use mur_common::agent::ToolPolicy;
use mur_common::hitl::surface::CLI_SURFACE;
use std::time::Duration;

const ASK_WAIT: Duration = Duration::from_secs(5);

/// Gate `calls` in turn `id` and drop the gate while it asks, as
/// `tasks/cancel` does. The calls in `allowed` are allowed on the CLI first.
/// Returns the `calls` array of the `tool/approval_needed`.
async fn stop_while_asking(
    w: &mut Wire,
    id: &str,
    calls: &[crate::llm::ToolCallResult],
    allowed: &[usize],
) -> Vec<serde_json::Value> {
    let gate = w.runner.gate_response(id, calls);
    tokio::pin!(gate);
    let asked = tokio::select! {
        _ = &mut gate => panic!("{id}: the gate ended before it was stopped"),
        n = tokio::time::timeout(ASK_WAIT, w.rx.recv()) => n.expect("asked in time").unwrap(),
    };
    let entries = asked["params"]["calls"].as_array().cloned().unwrap();
    for i in allowed {
        let hitl_id = entries[*i]["hitl_id"].as_str().unwrap();
        let waiting = w.pa.lock().await.remove(hitl_id).expect("still waiting");
        let _ = waiting.send(HitlDecision {
            release: None,
            allow: true,
            reason: None,
            surface: Some(CLI_SURFACE.into()),
            awaiting_human: false,
            refusal_code: None,
        });
    }
    entries
}

fn assert_held(entry: &serde_json::Value) {
    assert!(entry.get(REVIEWER_ELIGIBLE_FIELD).is_none(), "{entry:?}");
    assert_eq!(entry[REVIEWER_INELIGIBLE_FIELD], "denial_held", "{entry:?}");
}

#[tokio::test]
async fn stopping_instead_of_answering_holds_the_reviewer() {
    let mut w = wire(ToolPolicy::Allow, |r| r);
    w.begin("t1", None, true).await;
    let calls = stop_while_asking(&mut w, "t1", &[bash("c1", INSIDE)], &[]).await;
    assert_eq!(calls[0][REVIEWER_ELIGIBLE_FIELD], true, "eligible before");

    w.begin("t2", Some("t1"), true).await;
    let calls = stop_while_asking(&mut w, "t2", &[bash("c2", INSIDE)], &[]).await;
    assert_held(&calls[0]);
}

/// A deny beats an allow in one response, and a stop is a deny.
#[tokio::test]
async fn an_allow_before_the_stop_does_not_end_the_hold() {
    for allowed in [0, 1] {
        let mut w = wire(ToolPolicy::Allow, |r| r);
        w.begin("t1", None, true).await;
        w.runner.denial_ledger.hold_reviewer("t1");

        w.begin("t2", Some("t1"), true).await;
        let both = [bash("c1", INSIDE), bash("c2", "rm -rf build")];
        stop_while_asking(&mut w, "t2", &both, &[allowed]).await;

        w.begin("t3", Some("t2"), true).await;
        let calls = stop_while_asking(&mut w, "t3", &[bash("c3", INSIDE)], &[]).await;
        assert_held(&calls[0]);
    }
}

/// Every call was answered before the stop, so nothing was refused.
#[tokio::test]
async fn a_stop_after_the_last_answer_is_no_deny() {
    let mut w = wire(ToolPolicy::Allow, |r| r);
    w.begin("t1", None, true).await;
    w.runner.denial_ledger.hold_reviewer("t1");
    stop_while_asking(&mut w, "t1", &[bash("c1", INSIDE)], &[0]).await;
    assert!(!w.runner.denial_ledger.reviewer_held("t1"));
}
