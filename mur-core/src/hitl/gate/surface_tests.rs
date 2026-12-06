//! Gate A's prior-answer scan honours `HitlResponse.surface` (#2628).
//!
//! `scan_prior` used to accept a response on who signed it alone. A machine
//! answer (`auto`, `policy`, `reviewer`, `shadow`) signed by an accepted key
//! could then settle the gate for a person. Gate B already filters on
//! `mur_common::hitl::surface::is_human_surface` (#2627); gate A must too.

use super::*;
use mur_common::channel::ChannelActor;
use tempfile::TempDir;

fn destructive() -> ActionRequest {
    ActionRequest {
        tier: RiskTier::Destructive,
        tool_name: "bash".into(),
        tool_input: serde_json::json!({ "cmd": "rm -rf build" }),
        step_or_call_id: "s0".into(),
        agent_id: "mur".into(),
        summary: "rm".into(),
    }
}

/// Nobody is watching: park and report blocked.
fn unattended() -> GatePolicy {
    GatePolicy {
        yes: false,
        unanswered: Unanswered::Defer,
        auto_approve_tiers: vec![],
    }
}

fn request_count(home: &Path, ch: &str) -> usize {
    ChannelService::open(home)
        .unwrap()
        .load_events(ch)
        .unwrap()
        .iter()
        .filter(|e| e.kind == EventKind::HitlRequest)
        .count()
}

/// Answer `hitl_id` as the human actor, router-signed, from `surface`.
fn allow_from(home: &Path, ch: &str, hitl_id: &str, surface: &str) {
    answer_from(home, ch, hitl_id, surface, true);
}

/// Like `allow_from`, with the verdict chosen by the caller.
fn answer_from(home: &Path, ch: &str, hitl_id: &str, surface: &str, allow: bool) {
    let svc = ChannelService::open(home).unwrap();
    let req: HitlRequest = svc
        .load_events(ch)
        .unwrap()
        .iter()
        .filter(|e| e.kind == EventKind::HitlRequest)
        .filter_map(|e| serde_json::from_value::<HitlRequest>(e.payload.clone()).ok())
        .find(|r| r.hitl_id == hitl_id)
        .expect("request exists");
    let resp = HitlResponse {
        hitl_id: req.hitl_id,
        action_hash: req.action_hash,
        allow,
        reason: "test".into(),
        surface: surface.into(),
        issued_at: Some(chrono::Utc::now()),
        label: None,
    };
    crate::channel_writer::append_as_writer(
        &svc,
        home,
        ch,
        crate::channel_writer::Authorship::out_of_role(
            crate::channel_writer::Signer::ControlPlane,
            ChannelActor::local_human(),
        ),
        EventKind::HitlResponse,
        serde_json::to_value(&resp).unwrap(),
        None,
    )
    .unwrap();
}

/// Park a request, answer it from `surface`, then re-run the gate unattended.
/// Returns the second decision and how many requests exist afterwards.
async fn park_answer_rerun(surface: &str) -> (GateDecision, usize) {
    let tmp = TempDir::new().unwrap();
    let _router = crate::channel_writer::plant_writer_identity(tmp.path());
    let ch = ChannelService::open(tmp.path())
        .unwrap()
        .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let parked = gate(
        tmp.path(),
        &ch.id,
        &destructive(),
        &unattended(),
        None,
        None,
    )
    .await
    .unwrap();
    let id = parked.hitl_id.expect("parked");
    allow_from(tmp.path(), &ch.id, &id, surface);
    let next = gate(
        tmp.path(),
        &ch.id,
        &destructive(),
        &unattended(),
        None,
        None,
    )
    .await
    .unwrap();
    (next, request_count(tmp.path(), &ch.id))
}

#[tokio::test]
async fn a_non_human_surface_answer_does_not_settle_the_gate() {
    for surface in ["auto", "policy", "reviewer", "shadow", "unknown", "", "mcp"] {
        let (next, requests) = park_answer_rerun(surface).await;
        assert!(
            !next.allow && next.deferred,
            "a `{surface}` answer released the gate: {next:?}"
        );
        assert_eq!(requests, 2, "`{surface}`: the gate must ask afresh");
    }
}

#[tokio::test]
async fn a_human_surface_answer_still_settles_the_gate() {
    for surface in ["hub", "cli", "ios"] {
        let (next, _) = park_answer_rerun(surface).await;
        assert!(next.allow, "a `{surface}` answer must release: {next:?}");
    }
}

/// The machine answer still marks its request answered, so the request is
/// not offered as pending again: the gate asks afresh (a second request)
/// instead of pointing at a request that already has an answer.
#[tokio::test]
async fn a_non_human_surface_answer_still_marks_its_request_answered() {
    let (next, requests) = park_answer_rerun("reviewer").await;
    assert!(next.deferred && !next.allow, "{next:?}");
    assert_eq!(
        requests, 2,
        "a fresh request is parked, not the answered one"
    );
}

/// Park a request, answer it from `surface`, then wait on it directly — the
/// attended (`Unanswered::Wait`) path, which polls instead of re-scanning.
async fn park_answer_wait(surface: &str) -> GateDecision {
    let tmp = TempDir::new().unwrap();
    let _router = crate::channel_writer::plant_writer_identity(tmp.path());
    let ch = ChannelService::open(tmp.path())
        .unwrap()
        .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let parked = gate(
        tmp.path(),
        &ch.id,
        &destructive(),
        &unattended(),
        None,
        None,
    )
    .await
    .unwrap();
    let id = parked.hitl_id.clone().expect("parked");
    allow_from(tmp.path(), &ch.id, &id, surface);
    wait_for_response(
        tmp.path(),
        &ch.id,
        &id,
        &parked.action_hash,
        POLL_INTERVAL * 2,
    )
    .await
    .unwrap()
}

/// The wait loop applies the same surface rule as `scan_prior`: a machine
/// answer is ignored and the wait times out closed.
#[tokio::test]
async fn a_non_human_surface_answer_does_not_release_a_waiting_gate() {
    for surface in ["auto", "policy", "reviewer", "shadow", "unknown", "", "mcp"] {
        let d = park_answer_wait(surface).await;
        assert!(
            !d.allow && d.reason == "hitl timeout",
            "a `{surface}` answer released the waiting gate: {d:?}"
        );
    }
}

#[tokio::test]
async fn a_human_surface_answer_still_releases_a_waiting_gate() {
    for surface in ["hub", "cli", "ios"] {
        let d = park_answer_wait(surface).await;
        assert!(d.allow, "a `{surface}` answer must release: {d:?}");
    }
}

/// Intent (#2655): a machine voice is advisory, only a person decides. A
/// machine-surface *deny* is therefore ignored exactly like a machine allow:
/// it does not settle the gate, so the re-run asks again.
#[tokio::test]
async fn a_machine_surface_deny_does_not_settle_the_gate() {
    for surface in ["auto", "policy", "reviewer", "shadow", "unknown", "", "mcp"] {
        let tmp = TempDir::new().unwrap();
        let _router = crate::channel_writer::plant_writer_identity(tmp.path());
        let ch = ChannelService::open(tmp.path())
            .unwrap()
            .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
            .unwrap();
        let parked = gate(
            tmp.path(),
            &ch.id,
            &destructive(),
            &unattended(),
            None,
            None,
        )
        .await
        .unwrap();
        let id = parked.hitl_id.expect("parked");
        answer_from(tmp.path(), &ch.id, &id, surface, false);
        let next = gate(
            tmp.path(),
            &ch.id,
            &destructive(),
            &unattended(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            !next.allow && next.deferred && next.reason.starts_with("awaiting approval"),
            "a `{surface}` deny settled the gate: {next:?}"
        );
        assert_eq!(
            request_count(tmp.path(), &ch.id),
            2,
            "`{surface}`: the gate must ask afresh"
        );
    }
}

/// A machine answer recorded after a human allow does not override it: the
/// allow stands, nothing is deferred, and no new request is parked.
#[tokio::test]
async fn a_machine_answer_newer_than_a_human_allow_does_not_override_it() {
    // Only a machine *deny* can expose an override regression: a machine allow
    // leaves the outcome allow either way, so it proves nothing here.
    for machine_allow in [false] {
        let tmp = TempDir::new().unwrap();
        let _router = crate::channel_writer::plant_writer_identity(tmp.path());
        let ch = ChannelService::open(tmp.path())
            .unwrap()
            .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
            .unwrap();
        let parked = gate(
            tmp.path(),
            &ch.id,
            &destructive(),
            &unattended(),
            None,
            None,
        )
        .await
        .unwrap();
        let id = parked.hitl_id.expect("parked");
        allow_from(tmp.path(), &ch.id, &id, "cli");
        answer_from(tmp.path(), &ch.id, &id, "reviewer", machine_allow);
        let next = gate(
            tmp.path(),
            &ch.id,
            &destructive(),
            &unattended(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            next.allow && !next.deferred,
            "machine allow={machine_allow} overrode the human allow: {next:?}"
        );
        assert_eq!(request_count(tmp.path(), &ch.id), 1, "no new request");
    }
}

/// Wait path: a machine deny does not end the wait; it times out closed.
#[tokio::test]
async fn a_machine_surface_deny_does_not_release_or_end_a_waiting_gate() {
    for surface in ["auto", "policy", "reviewer", "shadow", "unknown", "", "mcp"] {
        let tmp = TempDir::new().unwrap();
        let _router = crate::channel_writer::plant_writer_identity(tmp.path());
        let ch = ChannelService::open(tmp.path())
            .unwrap()
            .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
            .unwrap();
        let parked = gate(
            tmp.path(),
            &ch.id,
            &destructive(),
            &unattended(),
            None,
            None,
        )
        .await
        .unwrap();
        let id = parked.hitl_id.clone().expect("parked");
        answer_from(tmp.path(), &ch.id, &id, surface, false);
        let d = wait_for_response(
            tmp.path(),
            &ch.id,
            &id,
            &parked.action_hash,
            POLL_INTERVAL * 2,
        )
        .await
        .unwrap();
        assert!(
            !d.allow && d.reason == "hitl timeout",
            "a `{surface}` deny settled the waiting gate: {d:?}"
        );
        assert_eq!(request_count(tmp.path(), &ch.id), 1);
    }
}

/// Wait path: a human allow stands even when a machine answer follows it.
#[tokio::test]
async fn a_machine_answer_after_a_human_allow_does_not_override_a_waiting_gate() {
    let tmp = TempDir::new().unwrap();
    let _router = crate::channel_writer::plant_writer_identity(tmp.path());
    let ch = ChannelService::open(tmp.path())
        .unwrap()
        .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let parked = gate(
        tmp.path(),
        &ch.id,
        &destructive(),
        &unattended(),
        None,
        None,
    )
    .await
    .unwrap();
    let id = parked.hitl_id.clone().expect("parked");
    allow_from(tmp.path(), &ch.id, &id, "cli");
    answer_from(tmp.path(), &ch.id, &id, "reviewer", false);
    let d = wait_for_response(
        tmp.path(),
        &ch.id,
        &id,
        &parked.action_hash,
        POLL_INTERVAL * 2,
    )
    .await
    .unwrap();
    assert!(d.allow, "the human allow must stand: {d:?}");
    assert!(
        !d.deferred && d.reason == "approved",
        "the human allow must stand cleanly: {d:?}"
    );
    assert_eq!(request_count(tmp.path(), &ch.id), 1);
}
