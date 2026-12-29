//! #2770: an attended ask that nobody answers within `hitl.timeout_secs`
//! parks (listed by `hitl/pending`, `tool/approval_extended` sent) instead of
//! turning into a "timed out" deny. Headless gates are unchanged.

use std::time::Duration;

use super::batch::{APPROVAL_EXTENDED_METHOD, BatchGate, PendingCall, ReviewerTriage, is_timeout};
use super::parked::{BACKGROUND_PARK_MAX, Parking};
use super::{HitlApprovals, HitlDecision};

pub(super) const TIMEOUT: Duration = Duration::from_secs(300);

pub(super) fn call(id: &str) -> PendingCall {
    PendingCall {
        detail: None,
        prompt: None,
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

pub(super) fn gate<'a>(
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
        release: None,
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
pub(super) async fn request_ids(
    rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
) -> Vec<String> {
    let n = rx.recv().await.expect("approval request");
    n["params"]["calls"]
        .as_array()
        .expect("calls")
        .iter()
        .map(|c| c["hitl_id"].as_str().expect("hitl_id").to_string())
        .collect()
}

pub(super) fn listed(p: &Parking) -> Vec<String> {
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
    assert_eq!(
        ext["params"]["reason"],
        super::batch::EXTENDED_REASON_TIMEOUT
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

pub(super) fn alerting(dir: &std::path::Path) -> (Parking, std::path::PathBuf) {
    let parking = Parking::default();
    let inbox = dir.join("companion/inbox");
    parking.set_alert(super::park_alert::ParkAlert {
        inbox_dir: inbox.clone(),
        agent: "mur".into(),
        locale: "en-US".into(),
    });
    (parking, inbox)
}

pub(super) fn inbox_entries(inbox: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(inbox)
        .map(|d| {
            d.filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Slice 2: a batch parked at the ordinary timeout is announced once in the
/// inbox, naming the first call and counting the rest.
#[tokio::test(start_paused = true)]
async fn timeout_park_writes_one_inbox_entry_per_batch() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a"), call("b")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    assert!(
        inbox_entries(&inbox).is_empty(),
        "announced before the timeout"
    );
    tokio::select! { _ = &mut ask => panic!("denied at timeout"), n = rx.recv() => { n.unwrap(); } };

    let entries = inbox_entries(&inbox);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(entries[0].contains("situation: approval_waiting"));
    assert!(entries[0].contains("(+1 more)"), "{}", entries[0]);
    assert!(entries[0].contains("mur agent hitl mur pending"));

    for id in &ids {
        assert!(respond(&approvals, id, true).await);
    }
    ask.await;
    assert!(
        inbox_entries(&inbox).is_empty(),
        "answered batch left its notice behind (#2839)"
    );
}

/// A move to the background parks too, but the user did that themselves and
/// #2712 already tells them — no inbox entry.
#[tokio::test(start_paused = true)]
async fn background_park_writes_no_inbox_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    parking.note_channel("t");
    assert_eq!(parking.set_background("t", true), Some(true));
    let ext = tokio::select! { _ = &mut ask => panic!("returned"), n = rx.recv() => n.unwrap() };
    assert_eq!(
        ext["params"]["reason"],
        super::batch::EXTENDED_REASON_BACKGROUND,
        "a client must be able to tell this from a timeout"
    );
    assert_eq!(listed(&parking), ids);
    // Well past the ordinary timeout: the wait is already parked, so the
    // timeout branch never runs and nothing is announced.
    tokio::time::advance(TIMEOUT * 2).await;
    assert!(respond(&approvals, &ids[0], true).await);
    assert!(ask.await["a"].allow);
    assert!(inbox_entries(&inbox).is_empty());
}

/// Review of #2838: the inbox entry must not wait behind a stream notifier
/// nobody is draining, and must list only the calls still unanswered.
#[tokio::test(start_paused = true)]
async fn timeout_alert_does_not_wait_on_a_full_notifier() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a"), call("b")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    assert!(
        respond(&approvals, &ids[1], false).await,
        "b answered first"
    );
    // Fill the notifier so the extension notice cannot be sent.
    tx.try_send(serde_json::json!({ "filler": true })).unwrap();
    tokio::select! {
        _ = &mut ask => panic!("a denied at timeout"),
        _ = tokio::time::sleep(TIMEOUT + Duration::from_secs(1)) => {}
    }

    let entries = inbox_entries(&inbox);
    assert_eq!(
        entries.len(),
        1,
        "alert blocked behind the notifier: {entries:?}"
    );
    assert!(
        !entries[0].contains("more)"),
        "answered call counted: {}",
        entries[0]
    );

    assert_eq!(rx.recv().await.unwrap()["filler"], true);
    let ext = tokio::select! { _ = &mut ask => panic!("returned"), n = rx.recv() => n.unwrap() };
    assert_eq!(ext["method"], APPROVAL_EXTENDED_METHOD);
    assert!(respond(&approvals, &ids[0], true).await);
    assert!(ask.await["a"].allow);
    assert!(inbox_entries(&inbox).is_empty(), "answered: retracted");
}

/// Review of #2835: an answer that lands while the timeout path waits for the
/// approvals lock must win — the call is neither listed in `hitl/pending` nor
/// named in an extension. The test holds the lock across the deadline, so
/// the escalation is forced to queue behind the answer every run.
#[tokio::test(start_paused = true)]
async fn answer_racing_the_park_is_not_parked() {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let parking = Parking::default();
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    let held = approvals.lock().await;
    // Run the gate past its deadline: it times out and blocks on the lock.
    tokio::select! {
        _ = &mut ask => unreachable!("settled without an answer"),
        () = tokio::time::sleep(TIMEOUT * 2) => {}
    }
    assert!(
        listed(&parking).is_empty(),
        "nothing parked before the lock"
    );
    let mut held = held;
    let sender = held.remove(&ids[0]).expect("still waiting");
    assert!(sender.send(answer(true)).is_ok());
    drop(held);

    let out = ask.await;
    assert!(out["a"].allow);
    assert!(!is_timeout(&out["a"]));
    assert!(
        listed(&parking).is_empty(),
        "an answered call is never listed"
    );
    assert!(rx.try_recv().is_err(), "no extension for an answered call");
}

/// Review of #2835: an answer already waiting when the gate first looks
/// after its deadline settles the call with no extension at all. Time is
/// moved past the deadline before the gate is polled again, so this holds
/// on every run rather than "at most one".
#[tokio::test(start_paused = true)]
async fn answer_waiting_at_the_deadline_never_escalates() {
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let parking = Parking::default();
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    tokio::time::advance(TIMEOUT * 2).await;
    assert!(respond(&approvals, &ids[0], false).await, "answer lost");

    let out = ask.await;
    assert!(!out["a"].allow);
    assert!(!is_timeout(&out["a"]), "an answer is not a timeout");
    assert!(listed(&parking).is_empty());
    assert!(rx.try_recv().is_err(), "no extension once answered");
}

/// #2839: a batch with one call still unanswered keeps its notice; only once
/// every call is settled is the entry retracted.
#[tokio::test(start_paused = true)]
async fn partly_answered_batch_keeps_its_inbox_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a"), call("b")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    tokio::select! { _ = &mut ask => panic!("denied at timeout"), n = rx.recv() => { n.unwrap(); } };
    assert_eq!(inbox_entries(&inbox).len(), 1);

    assert!(respond(&approvals, &ids[0], true).await);
    tokio::select! {
        _ = &mut ask => panic!("settled with b still waiting"),
        () = tokio::time::sleep(Duration::from_secs(60)) => {}
    }
    assert_eq!(
        inbox_entries(&inbox).len(),
        1,
        "b is still waiting: the notice must stay"
    );

    assert!(respond(&approvals, &ids[1], false).await);
    ask.await;
    assert!(inbox_entries(&inbox).is_empty(), "all answered: retracted");
}

/// #2839: the parked wait running out (nobody ever answers) retracts too.
#[tokio::test(start_paused = true)]
async fn expired_parked_batch_retracts_its_inbox_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let out = gate(&approvals, &tx, Some(&parking))
        .ask(vec![call("a")])
        .await;
    assert!(is_timeout(&out["a"]));
    assert!(inbox_entries(&inbox).is_empty(), "expired: retracted");
}

/// #2839: a cancelled ask (its future dropped) must not leave the notice.
#[tokio::test(start_paused = true)]
async fn cancelled_ask_retracts_its_inbox_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let g = gate(&approvals, &tx, Some(&parking));
    {
        let ask = g.ask(vec![call("a")]);
        tokio::pin!(ask);
        let _ =
            tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
        tokio::select! { _ = &mut ask => panic!("denied"), n = rx.recv() => { n.unwrap(); } };
        assert_eq!(inbox_entries(&inbox).len(), 1);
    }
    assert!(inbox_entries(&inbox).is_empty(), "cancelled: retracted");
}

/// #2839: a retraction that fails only warns; the approval outcome stands.
#[tokio::test(start_paused = true)]
async fn failed_retraction_does_not_change_the_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    tokio::select! { _ = &mut ask => panic!("denied"), n = rx.recv() => { n.unwrap(); } };
    // Swap the entry for a non-empty directory: `remove_file` refuses it.
    let entry = std::fs::read_dir(&inbox)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::remove_file(&entry).unwrap();
    std::fs::create_dir_all(entry.join("keep")).unwrap();

    assert!(respond(&approvals, &ids[0], true).await);
    let out = ask.await;
    assert!(out["a"].allow, "outcome must not depend on the retraction");
}

/// #2839: an entry that is already gone (the user cleared their inbox) is
/// not an error either.
#[tokio::test(start_paused = true)]
async fn retracting_an_already_removed_entry_is_fine() {
    let dir = tempfile::tempdir().unwrap();
    let (parking, inbox) = alerting(dir.path());
    let approvals: HitlApprovals = Default::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let g = gate(&approvals, &tx, Some(&parking));

    let ask = g.ask(vec![call("a")]);
    tokio::pin!(ask);
    let ids = tokio::select! { _ = &mut ask => unreachable!(), ids = request_ids(&mut rx) => ids };
    tokio::select! { _ = &mut ask => panic!("denied"), n = rx.recv() => { n.unwrap(); } };
    for e in std::fs::read_dir(&inbox).unwrap() {
        std::fs::remove_file(e.unwrap().path()).unwrap();
    }
    assert!(respond(&approvals, &ids[0], true).await);
    assert!(ask.await["a"].allow);
}
