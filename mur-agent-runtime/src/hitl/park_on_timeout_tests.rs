//! #2770: an attended ask that nobody answers within `hitl.timeout_secs`
//! parks (listed by `hitl/pending`, `tool/approval_extended` sent) instead of
//! turning into a "timed out" deny. Headless gates are unchanged.

use std::time::Duration;

use super::batch::{APPROVAL_EXTENDED_METHOD, BatchGate, PendingCall, ReviewerTriage, is_timeout};
use super::parked::{BACKGROUND_PARK_MAX, Parking};
use super::{HitlApprovals, HitlDecision};

const TIMEOUT: Duration = Duration::from_secs(300);

fn call(id: &str) -> PendingCall {
    PendingCall {
        call_id: id.into(),
        step_id: format!("step-{id}"),
        tool_name: "bash".into(),
        tool_input: serde_json::json!({ "command": id }),
        action_hash: format!("hash-{id}"),
        risk: None,
        one_shot: false,
        origin: Default::default(),
        static_risk: mur_common::hitl::RiskTier::Write,
        reviewer: ReviewerTriage::OutOfScope,
    }
}

fn gate<'a>(
    approvals: &'a HitlApprovals,
    tx: &'a tokio::sync::mpsc::Sender<serde_json::Value>,
    watch: Option<&'a Parking>,
) -> BatchGate<'a> {
    BatchGate {
        task_id: "t",
        timeout: TIMEOUT,
        approvals,
        notifier: tx,
        store: None,
        remember: true,
        shim_trust: None,
        parking: None,
        background_watch: watch,
        reviewer_registry: None,
    }
}

fn answer(allow: bool) -> HitlDecision {
    HitlDecision {
        allow,
        reason: (!allow).then(|| "no".into()),
        surface: Some("test".into()),
        awaiting_human: false,
        refusal_code: None,
    }
}

/// Answer `hitl_id` once it is registered; true if a sender was waiting.
async fn respond(approvals: &HitlApprovals, hitl_id: &str, allow: bool) -> bool {
    match approvals.lock().await.remove(hitl_id) {
        Some(s) => s.send(answer(allow)).is_ok(),
        None => false,
    }
}

/// The hitl_ids of the one approval request the gate sent, in call order.
async fn request_ids(rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>) -> Vec<String> {
    let n = rx.recv().await.expect("approval request");
    n["params"]["calls"]
        .as_array()
        .expect("calls")
        .iter()
        .map(|c| c["hitl_id"].as_str().expect("hitl_id").to_string())
        .collect()
}

fn listed(p: &Parking) -> Vec<String> {
    p.list().into_iter().map(|c| c.hitl_id).collect()
}

/// Past the ordinary timeout the call is parked and announced, then an
/// approval still runs it — in place, once.
#[tokio::test(start_paused = true)]
async fn unanswered_attended_call_parks_then_approve_allows() {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let parking = Parking::default();
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! {
        _ = &mut ask => panic!("returned before anyone answered"),
        ids = request_ids(&mut rx) => ids,
    };
    let ext = tokio::select! {
        _ = &mut ask => panic!("denied at the ordinary timeout instead of parking"),
        n = rx.recv() => n.expect("approval_extended"),
    };
    assert_eq!(ext["method"], APPROVAL_EXTENDED_METHOD);
    assert_eq!(ext["params"]["hitl_ids"], serde_json::json!(ids));
    assert_eq!(
        ext["params"]["timeout_ms"],
        BACKGROUND_PARK_MAX.as_millis() as u64
    );
    assert_eq!(listed(&parking), ids);

    // An hour after the ordinary timeout, the call is still answerable.
    tokio::time::advance(Duration::from_secs(3600)).await;
    assert!(respond(&approvals, &ids[0], true).await);
    let out = ask.await;
    assert!(out["a"].allow);
    assert!(listed(&parking).is_empty(), "settled call stays listed");
}

/// A deny after the park is an ordinary deny, not a timeout.
#[tokio::test(start_paused = true)]
async fn deny_after_park_is_a_human_deny() {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let parking = Parking::default();
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    tokio::select! { _ = &mut ask => panic!("denied at timeout"), n = rx.recv() => { n.unwrap(); } };
    assert!(respond(&approvals, &ids[0], false).await);
    let d = &ask.await["a"];
    assert!(!d.allow);
    assert!(!is_timeout(d), "a human deny must not read as a timeout");
}

/// The parked wait is bounded: past `BACKGROUND_PARK_MAX` it is the usual
/// timeout deny, unlisted, and the sender is dropped so it cannot run later.
#[tokio::test(start_paused = true)]
async fn parked_wait_still_ends_at_the_park_max() {
    let approvals: HitlApprovals = Default::default();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let parking = Parking::default();
    let out = gate(&approvals, &tx, Some(&parking))
        .ask(vec![call("a")])
        .await;
    assert!(is_timeout(&out["a"]));
    assert!(listed(&parking).is_empty());
    assert!(
        approvals.lock().await.is_empty(),
        "a late answer must have nowhere to land"
    );
}

/// Batch of two: the first is answered in time, so only the second parks.
#[tokio::test(start_paused = true)]
async fn only_the_unanswered_rest_of_a_batch_parks() {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let parking = Parking::default();
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a"), call("b")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    assert!(respond(&approvals, &ids[0], true).await);
    let ext = tokio::select! {
        _ = &mut ask => panic!("second call denied at timeout"),
        n = rx.recv() => n.unwrap(),
    };
    assert_eq!(
        ext["params"]["hitl_ids"],
        serde_json::json!([ids[1].clone()])
    );
    assert_eq!(listed(&parking), vec![ids[1].clone()]);
    assert!(respond(&approvals, &ids[1], true).await);
    let out = ask.await;
    assert!(out["a"].allow && out["b"].allow);
}

/// Regression: a headless gate (no `background_watch`) still denies at the
/// ordinary timeout — `--wait-approval` windows are #2085's, not this.
#[tokio::test(start_paused = true)]
async fn headless_gate_still_times_out() {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let out = gate(&approvals, &tx, None).ask(vec![call("a")]).await;
    assert!(is_timeout(&out["a"]));
    rx.recv().await.expect("approval request");
    assert!(
        rx.try_recv().is_err(),
        "headless gate must not announce an extension"
    );
}

/// Review of #2835: a later call answered before an earlier one times out is
/// settled, so it must not be parked or announced — `hitl/pending` would list
/// a call nobody can answer again.
#[tokio::test(start_paused = true)]
async fn a_call_answered_out_of_order_is_not_parked() {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let parking = Parking::default();
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a"), call("b")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    assert!(
        respond(&approvals, &ids[1], false).await,
        "b answered first"
    );
    let ext = tokio::select! {
        _ = &mut ask => panic!("a denied at timeout"),
        n = rx.recv() => n.unwrap(),
    };
    assert_eq!(ext["method"], APPROVAL_EXTENDED_METHOD);
    assert_eq!(
        ext["params"]["hitl_ids"],
        serde_json::json!([ids[0].clone()])
    );
    assert_eq!(listed(&parking), vec![ids[0].clone()], "b is not pending");
    assert!(respond(&approvals, &ids[0], true).await);
    let out = ask.await;
    assert!(out["a"].allow, "a: the late human approve");
    assert!(
        !out["b"].allow && !is_timeout(&out["b"]),
        "b: the human deny"
    );
    assert!(listed(&parking).is_empty());
}

/// An answer landing on the very instant the ordinary timeout fires settles
/// exactly once, as that answer, and leaves nothing in `hitl/pending`,
/// whichever of the two the scheduler runs first.
async fn answer_at_the_deadline(allow: bool) {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let parking = Parking::default();
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    let at = tokio::time::Instant::now() + TIMEOUT;
    let answerer = async {
        tokio::time::sleep_until(at).await;
        assert!(respond(&approvals, &ids[0], allow).await, "answer lost");
    };
    let (out, ()) = tokio::join!(&mut ask, answerer);
    assert_eq!(out["a"].allow, allow);
    assert!(!is_timeout(&out["a"]), "an answer is not a timeout");
    assert!(listed(&parking).is_empty(), "nothing left pending");
    // At most one extension, and only if it went out before the answer.
    let mut extensions = 0;
    while let Ok(n) = rx.try_recv() {
        assert_eq!(n["method"], APPROVAL_EXTENDED_METHOD);
        extensions += 1;
    }
    assert!(extensions <= 1);
}

#[tokio::test(start_paused = true)]
async fn approve_at_the_deadline_settles_once() {
    answer_at_the_deadline(true).await;
}

#[tokio::test(start_paused = true)]
async fn deny_at_the_deadline_settles_once() {
    answer_at_the_deadline(false).await;
}

/// Review of #2835: backpressure on the notifier. The client is not draining,
/// so the extension notice blocks after the call is already parked; a human
/// answer landing in that window settles exactly once, as that answer, and
/// leaves nothing in `hitl/pending` once the notifier drains.
async fn answer_while_the_notifier_is_full(allow: bool) {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let parking = Parking::default();
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    // Fill the only slot: the extension notice will have to wait for it.
    tx.send(serde_json::json!({ "filler": true }))
        .await
        .unwrap();
    tokio::select! {
        _ = &mut ask => panic!("settled with nobody answering"),
        () = tokio::time::sleep(TIMEOUT + Duration::from_secs(1)) => {}
    }
    assert_eq!(listed(&parking), ids, "parked before the notice went out");

    assert!(respond(&approvals, &ids[0], allow).await, "answer lost");
    let filler = rx.recv().await.expect("filler");
    assert_eq!(filler["filler"], true);
    let (out, ext) = tokio::join!(&mut ask, rx.recv());
    let ext = ext.expect("approval_extended");
    assert_eq!(ext["method"], APPROVAL_EXTENDED_METHOD);
    assert_eq!(ext["params"]["hitl_ids"], serde_json::json!(ids));

    assert_eq!(out["a"].allow, allow);
    assert!(!is_timeout(&out["a"]), "an answer is not a timeout");
    assert!(listed(&parking).is_empty(), "settled call stays listed");
    assert!(approvals.lock().await.is_empty(), "no sender left behind");
    assert!(rx.try_recv().is_err(), "exactly one extension");
}

#[tokio::test(start_paused = true)]
async fn approve_while_the_notifier_is_full_settles_once() {
    answer_while_the_notifier_is_full(true).await;
}

#[tokio::test(start_paused = true)]
async fn deny_while_the_notifier_is_full_settles_once() {
    answer_while_the_notifier_is_full(false).await;
}
