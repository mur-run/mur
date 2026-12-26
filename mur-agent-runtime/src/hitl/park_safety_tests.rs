//! Review of #2838: the two HITL guarantees parking must not weaken.
//!
//! 1. Unattended (headless) gates never park, never announce, and never
//!    remember a timeout: an unanswered ask comes back as "still needs
//!    approval" (`is_timeout`), which the caller defers — it is not a deny.
//! 2. Remembered decisions match on `action_hash`: an answer given after a
//!    park settles the next identical call, and only that one.

use std::sync::Arc;

use mur_common::hitl::HitlResponse;
use mur_common::identity::AgentIdentity;

use super::batch::{BatchGate, is_timeout};
use super::park_on_timeout_tests::{TIMEOUT, alerting, call, gate, inbox_entries, request_ids};
use super::parked::Parking;
use super::store::{ChannelDecisionStore, DecisionStore, Settled};
use super::{HitlApprovals, HitlDecision};

fn store(home: &std::path::Path) -> Arc<dyn DecisionStore> {
    Arc::new(ChannelDecisionStore::new(
        home.to_path_buf(),
        "qa".into(),
        Arc::new(AgentIdentity::generate()),
        0,
    ))
}

/// A human answer from the terminal — a surface the store lets settle.
fn human(allow: bool) -> HitlDecision {
    HitlDecision {
        release: None,
        allow,
        reason: (!allow).then(|| "no".into()),
        surface: Some(mur_common::hitl::surface::CLI_SURFACE.into()),
        awaiting_human: false,
        refusal_code: None,
    }
}

/// A headless gate: `parking` set, nothing watched — how an unattended turn
/// asks. The alert is wired so a stray write would be seen.
fn headless<'a>(
    approvals: &'a HitlApprovals,
    tx: &'a tokio::sync::mpsc::Sender<serde_json::Value>,
    parking: &'a Parking,
    store: &'a Arc<dyn DecisionStore>,
) -> BatchGate<'a> {
    BatchGate {
        parking: Some(parking),
        store: Some(store),
        ..gate(approvals, tx, None)
    }
}

#[tokio::test(start_paused = true)]
async fn unattended_ask_defers_without_alert_or_memory() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let s = store(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);

    let out = headless(&approvals, &tx, &parking, &s)
        .ask(vec![call("a")])
        .await;

    assert!(
        is_timeout(&out["a"]),
        "must read as still waiting: {:?}",
        out["a"]
    );
    assert!(!out["a"].allow);
    rx.recv().await.expect("approval request");
    assert!(
        rx.try_recv().is_err(),
        "no extension notice for a headless ask"
    );
    assert!(inbox_entries(&inbox).is_empty(), "headless ask announced");
    assert!(
        parking.list().is_empty(),
        "a headless ask whose wait ran out must not stay listed as parked"
    );
    assert_eq!(
        s.lookup(&call("a").action_hash).await,
        None,
        "a timeout was remembered as a deny"
    );
}

/// An attended ask that parks and then runs out at the park max is still a
/// timeout, never a remembered deny: the next identical call asks again.
#[tokio::test(start_paused = true)]
async fn parked_then_expired_is_not_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    let parking = Parking::default();
    let approvals: HitlApprovals = Default::default();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let g = BatchGate {
        store: Some(&s),
        ..gate(&approvals, &tx, Some(&parking))
    };
    let out = g.ask(vec![call("a")]).await;
    assert!(is_timeout(&out["a"]));
    assert_eq!(s.lookup(&call("a").action_hash).await, None);
}

/// An answer given after the park is recorded under the call's
/// `action_hash`: the same action is settled next time, another is asked.
#[tokio::test(start_paused = true)]
async fn answer_after_park_settles_by_action_hash() {
    for allow in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = store(dir.path());
        let parking = Parking::default();
        let approvals: HitlApprovals = Default::default();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let g = BatchGate {
            store: Some(&s),
            ..gate(&approvals, &tx, Some(&parking))
        };

        let ask = g.ask(vec![call("a")]);
        tokio::pin!(ask);
        let ids =
            tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
        tokio::select! { _ = &mut ask => panic!("denied at timeout"), n = rx.recv() => { n.unwrap(); } };
        tokio::time::advance(TIMEOUT * 4).await;
        let sender = approvals
            .lock()
            .await
            .remove(&ids[0])
            .expect("still waiting");
        sender.send(human(allow)).unwrap();
        assert_eq!(ask.await["a"].allow, allow);

        let want = if allow { Settled::Allow } else { Settled::Deny };
        assert_eq!(s.lookup(&call("a").action_hash).await, Some(want));
        let (settled, asked) = g.recall(vec![call("a"), call("b")]).await;
        assert_eq!(settled["a"].allow, allow, "same action_hash");
        assert_eq!(asked.len(), 1, "a different action_hash is asked again");
        assert_eq!(asked[0].action_hash, call("b").action_hash);
    }
}

/// The record is keyed by `action_hash`, not by `hitl_id`: a response that
/// only shares the id settles nothing.
#[tokio::test]
async fn store_matches_on_action_hash_not_hitl_id() {
    let dir = tempfile::tempdir().unwrap();
    let s = store(dir.path());
    s.record(HitlResponse {
        reviewer_verdict: None,
        hitl_id: "same-id".into(),
        action_hash: "hash-x".into(),
        allow: true,
        reason: String::new(),
        surface: mur_common::hitl::surface::CLI_SURFACE.into(),
        issued_at: Some(chrono::Utc::now()),
        label: None,
    })
    .await;
    assert_eq!(s.lookup("hash-x").await, Some(Settled::Allow));
    assert_eq!(s.lookup("same-id").await, None);
    assert_eq!(s.lookup("hash-y").await, None);
}

/// Re-review of #2838: an answer cannot slip in between deciding which calls
/// are still waiting and announcing them. A probe runs at the exact point the
/// inbox entry is written and tries to answer "b" right there; it must find
/// the approvals lock still held, so the entry names only calls that really
/// are waiting. Deterministic: the probe fires in that spot on every run.
#[tokio::test(start_paused = true)]
async fn an_answer_cannot_land_between_the_check_and_the_announcement() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a"), call("b")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };

    let slipped_in = Arc::new(AtomicBool::new(false));
    let probed = Arc::new(AtomicBool::new(false));
    {
        let (approvals, b, slipped_in, probed) = (
            approvals.clone(),
            ids[1].clone(),
            slipped_in.clone(),
            probed.clone(),
        );
        parking.set_before_announce(move || {
            probed.store(true, Ordering::SeqCst);
            // Exactly what an answer does: take the sender out, then send.
            if let Ok(mut pa) = approvals.try_lock()
                && let Some(s) = pa.remove(&b)
            {
                slipped_in.store(true, Ordering::SeqCst);
                let _ = s.send(human(false));
            }
        });
    }

    let ext = tokio::select! {
        _ = &mut ask => panic!("denied at timeout"),
        n = rx.recv() => n.unwrap(),
    };
    assert!(probed.load(Ordering::SeqCst), "the probe never ran");
    assert!(
        !slipped_in.load(Ordering::SeqCst),
        "an answer landed between the check and the announcement"
    );
    let entries = inbox_entries(&inbox);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(
        entries[0].contains("1 more)"),
        "both calls named: {}",
        entries[0]
    );
    assert_eq!(ext["params"]["hitl_ids"].as_array().unwrap().len(), 2);

    // Once the announcement is out the lock is free again: answers settle.
    for (id, allow) in [(&ids[0], true), (&ids[1], false)] {
        let s = approvals.lock().await.remove(id).expect("still waiting");
        s.send(human(allow)).unwrap();
    }
    let out = ask.await;
    assert!(out["a"].allow);
    assert!(!out["b"].allow);
    assert!(inbox_entries(&inbox).is_empty(), "all answered: retracted");
}
