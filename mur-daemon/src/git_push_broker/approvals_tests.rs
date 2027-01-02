//! What a panic on one row may and may not affect (#3347).

use super::*;
use mur_common::git_push::status_dir;
use mur_common::identity::AgentIdentity;
use mur_core::channel_writer::{Authorship, Signer};
use mur_git_broker::constants::ACTION_VERSION;
use mur_git_broker::oid::ObjectFormat;
use mur_git_broker::pending::Submitted;
use mur_git_broker::policy::BrokerLimits;

const AGENT: &str = "bob";
const POISON: &str = "poison";

fn home() -> tempfile::TempDir {
    let h = tempfile::tempdir().unwrap();
    std::fs::write(
        h.path().join("config.yaml"),
        format!("git_push:\n  enabled: true\n  agents: [{AGENT}]\n"),
    )
    .unwrap();
    AgentIdentity::generate()
        .save(&h.path().join("agents").join(CONTROL_PLANE_AGENT))
        .unwrap();
    h
}

fn key(id: &str) -> RequestKey {
    RequestKey {
        agent_id: AGENT.into(),
        task_id: "t1".into(),
        request_id: id.into(),
    }
}

/// A row waiting for a human, with the status intake would have published. Returns its hash.
fn pend(home: &Path, slot: &BrokerSlot, id: &str) -> String {
    let doc: ActionDocument = serde_json::from_value(serde_json::json!({
        "version": ACTION_VERSION, "agent_id": AGENT, "task_id": "t1", "enrollment_epoch": 1,
        "request_id": id, "repo_id": "repo", "repo_identity": "id",
        "object_format": ObjectFormat::Sha1, "remote_id": "origin",
        "canonical_remote_endpoint": "file:///r", "remote_policy_digest": "d",
        "ref_policy_digest": "d", "force": false, "delete": false,
        "updates": [{"ref": "refs/heads/agent/x", "old_sha": "a".repeat(40), "new_sha": "b".repeat(40)}],
    }))
    .unwrap();
    let hash = doc.action_hash().unwrap();
    let broker = slot.get(home).unwrap();
    let new = broker
        .store()
        .submit(
            &key(id),
            &doc,
            &hash,
            chrono::Utc::now(),
            &BrokerLimits::default(),
        )
        .unwrap();
    assert!(matches!(new, Submitted::New));
    broker.store().to_pending(&key(id), "digest").unwrap();
    publish(home, AGENT, id, "pending_approval", None, Some(&hash)).unwrap();
    hash
}

fn deny(home: &Path, id: &str, hash: &str) {
    append_as_writer(
        &ChannelService::open(home).unwrap(),
        home,
        BROKER_CHANNEL_ID,
        Authorship::out_of_role(Signer::ControlPlane, ChannelActor::local_human()),
        EventKind::HitlResponse,
        serde_json::json!({
            "hitl_id": id, "action_hash": hash, "allow": false,
            "reason": "", "surface": "cli", "issued_at": chrono::Utc::now(),
        }),
        None,
    )
    .unwrap();
}

/// Three rows, asked about and answered; the poisoned one is in the middle.
fn answered(home: &Path, slot: &BrokerSlot) {
    let rows = ["a", POISON, "z"].map(|id| (id, pend(home, slot, id)));
    approval_pass(home, slot);
    for (id, hash) in &rows {
        deny(home, id, hash);
    }
}

fn state(home: &Path, slot: &BrokerSlot, id: &str) -> State {
    let broker = slot.get(home).unwrap();
    broker.store().get(&key(id)).unwrap().unwrap().state
}

fn status(home: &Path, id: &str) -> String {
    std::fs::read_to_string(status_dir(home, AGENT).join(format!("{id}.yaml"))).unwrap()
}

fn question_panics_on_poison(row: &Row) -> anyhow::Result<HitlRequest> {
    assert!(row.key.request_id != POISON, "poison");
    request_for(row)
}

fn question_fails_on_poison(row: &Row) -> anyhow::Result<HitlRequest> {
    anyhow::ensure!(row.key.request_id != POISON, "poison");
    request_for(row)
}

#[test]
fn a_row_that_cannot_be_asked_about_does_not_keep_the_others_from_being_asked() {
    for question in [question_panics_on_poison, question_fails_on_poison] {
        let h = home();
        let slot = BrokerSlot::default();
        for id in ["a", POISON, "z"] {
            pend(h.path(), &slot, id);
        }
        pass_steps(h.path(), &slot, &Steps { question, ..STEPS });
        let events = ChannelService::open(h.path())
            .unwrap()
            .load_events(BROKER_CHANNEL_ID)
            .unwrap();
        assert!(has_request(&events, "a"));
        assert!(!has_request(&events, POISON));
        assert!(has_request(&events, "z"));
    }
}

fn panics_before_the_push(broker: &Broker, f: &Folded, allow: bool) -> Result<(), BrokerError> {
    if f.key.request_id == POISON {
        broker.store().panic_while_locked_for_test();
    }
    act(broker, f, allow)
}

#[test]
fn a_panic_before_the_push_leaves_that_row_pending_and_the_others_are_settled() {
    let h = home();
    let slot = BrokerSlot::default();
    answered(h.path(), &slot);
    let steps = Steps {
        act: panics_before_the_push,
        ..STEPS
    };
    pass_steps(h.path(), &slot, &steps);

    for id in ["a", "z"] {
        assert_eq!(state(h.path(), &slot, id), State::Denied, "{id}");
        assert!(status(h.path(), id).contains("state: denied"), "{id}");
    }
    assert_eq!(state(h.path(), &slot, POISON), State::PendingApproval);
    assert!(status(h.path(), POISON).contains("state: pending_approval"));

    // The answer was not spent, so it still counts once the row can be handled.
    approval_pass(h.path(), &slot);
    assert_eq!(state(h.path(), &slot, POISON), State::Denied);
}

fn panics_during_the_push(broker: &Broker, f: &Folded, allow: bool) -> Result<(), BrokerError> {
    if f.key.request_id == POISON {
        let store = broker.store();
        store.force_state_for_test(&f.key, State::Executing)?;
        panic!("push");
    }
    act(broker, f, allow)
}

#[test]
fn a_panic_during_the_push_tells_the_agent_the_outcome_is_unknown() {
    let h = home();
    let slot = BrokerSlot::default();
    answered(h.path(), &slot);
    let steps = Steps {
        act: panics_during_the_push,
        ..STEPS
    };
    pass_steps(h.path(), &slot, &steps);

    assert!(
        status(h.path(), POISON).contains("state: outcome_unknown"),
        "{}",
        status(h.path(), POISON)
    );
    assert_eq!(state(h.path(), &slot, POISON), State::OutcomeUnknown);
    assert_eq!(state(h.path(), &slot, "z"), State::Denied);
}

/// The same after `murmurd` was killed: a new process, so a new slot.
#[test]
fn a_restart_corrects_the_status_of_rows_it_ends_and_no_other() {
    let h = home();
    let slot = BrokerSlot::default();
    for (id, left_in) in [
        ("pushing", Some(State::Executing)),
        ("accepted", Some(State::Approved)),
        ("reused", Some(State::Executing)),
        ("waiting", None),
    ] {
        pend(h.path(), &slot, id);
        if let Some(s) = left_in {
            let broker = slot.get(h.path()).unwrap();
            broker.store().force_state_for_test(&key(id), s).unwrap();
        }
    }
    // Another task's request with the same id owns this status file.
    publish(
        h.path(),
        AGENT,
        "reused",
        "pending_approval",
        None,
        Some("other"),
    )
    .unwrap();
    drop(slot);

    approval_pass(h.path(), &BrokerSlot::default());
    for (id, want) in [
        ("pushing", "outcome_unknown"),
        ("accepted", "approval_expired"),
        ("reused", "pending_approval"),
        ("waiting", "pending_approval"),
    ] {
        let s = status(h.path(), id);
        assert!(s.contains(&format!("state: {want}\n")), "{id}: {s}");
    }
}
