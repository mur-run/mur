//! Shared fixtures for the gate's test modules (#2657).
//!
//! One definition of "a destructive action", "an unattended policy", "the
//! requests on a channel" and "a router-signed answer", so the test files
//! cannot drift apart on them.

use super::*;
use crate::channel_writer::Authorship;
use mur_common::channel::ChannelActor;

/// A harmless `bash` call at `tier`.
pub(super) fn req(tier: RiskTier) -> ActionRequest {
    ActionRequest {
        tier,
        tool_name: "bash".into(),
        tool_input: serde_json::json!({ "cmd": "echo hi" }),
        step_or_call_id: "s0".into(),
        agent_id: "mur".into(),
        summary: "echo".into(),
    }
}

/// A destructive `bash` call — the tier no grant can lift.
pub(super) fn destructive() -> ActionRequest {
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
pub(super) fn unattended() -> GatePolicy {
    GatePolicy {
        yes: false,
        unanswered: Unanswered::Defer,
        auto_approve_tiers: vec![],
    }
}

/// Every `HitlRequest` on `ch`, oldest first.
pub(super) fn requests(home: &Path, ch: &str) -> Vec<HitlRequest> {
    ChannelService::open(home)
        .unwrap()
        .load_events(ch)
        .unwrap()
        .iter()
        .filter(|e| e.kind == EventKind::HitlRequest)
        .filter_map(|e| serde_json::from_value::<HitlRequest>(e.payload.clone()).ok())
        .collect()
}

/// The ids of every `HitlRequest` on `ch`, oldest first.
pub(super) fn request_ids(home: &Path, ch: &str) -> Vec<String> {
    requests(home, ch).into_iter().map(|r| r.hitl_id).collect()
}

/// Answer the parked request `hitl_id` on `ch`, router-signed, the way
/// `mur channel approve` does it: echo the request's own `action_hash` so the
/// pin re-verify passes, and sign through `append_as_writer` — under
/// `MUR_CHANNEL_REQUIRE_SIG=1` the gate drops an unsigned `HitlResponse`, so
/// an unsigned fixture would answer on a path no real approval takes.
/// Callers must have planted a router identity (`plant_writer_identity`).
pub(super) fn answer_signed(
    home: &Path,
    ch: &str,
    hitl_id: &str,
    allow: bool,
    surface: &str,
    authorship: Authorship<'_>,
) {
    let req = requests(home, ch)
        .into_iter()
        .find(|r| r.hitl_id == hitl_id)
        .expect("request exists");
    let resp = HitlResponse {
        reviewer_verdict: None,
        hitl_id: req.hitl_id,
        action_hash: req.action_hash,
        allow,
        reason: "test".into(),
        surface: surface.into(),
        issued_at: Some(chrono::Utc::now()),
        label: None,
    };
    let svc = ChannelService::open(home).unwrap();
    crate::channel_writer::append_as_writer(
        &svc,
        home,
        ch,
        authorship,
        EventKind::HitlResponse,
        serde_json::to_value(&resp).unwrap(),
        None,
    )
    .unwrap();
}

/// The router's key speaking as `actor` — how the human's answer and the
/// gate's own audit record are both signed.
pub(super) fn control_plane_as(actor: ChannelActor) -> Authorship<'static> {
    Authorship::out_of_role(crate::channel_writer::Signer::ControlPlane, actor)
}

/// The local human answering from the CLI (`mur channel approve`).
pub(super) fn answer_human(home: &Path, ch: &str, hitl_id: &str, allow: bool) {
    answer_signed(home, ch, hitl_id, allow, "cli", Authorship::local_human());
}

/// A destructive `bash` call running `cmd` (summary = `cmd`), for tests
/// that need several distinct actions.
pub(super) fn destructive_cmd(cmd: &str) -> ActionRequest {
    ActionRequest {
        tool_input: serde_json::json!({ "cmd": cmd }),
        summary: cmd.into(),
        ..destructive()
    }
}

/// Someone is at the terminal: wait for the answer instead of parking.
pub(super) fn attended() -> GatePolicy {
    GatePolicy {
        yes: false,
        unanswered: Unanswered::Wait,
        auto_approve_tiers: vec![],
    }
}

/// A disk-keyed home (router identity planted, so every router append seals
/// the head) and one workflow channel in it.
pub(super) fn setup() -> (tempfile::TempDir, String) {
    let tmp = tempfile::TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let ch = ChannelService::open(tmp.path())
        .unwrap()
        .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    (tmp, ch.id)
}

/// The `action_hash` the gate computes for `a` on `ch`.
pub(super) fn hash_of(ch: &str, a: &ActionRequest) -> String {
    action_hash(
        &a.tool_name,
        &a.tool_input,
        ch,
        &a.step_or_call_id,
        &a.agent_id,
    )
}

/// `d` before now.
pub(super) fn ago(d: chrono::Duration) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() - d
}

/// Append a router-signed event speaking as `actor`, as the router would.
pub(super) fn append_router(
    home: &Path,
    ch: &str,
    actor: ChannelActor,
    kind: EventKind,
    payload: serde_json::Value,
) {
    let svc = ChannelService::open(home).unwrap();
    crate::channel_writer::append_as_writer(
        &svc,
        home,
        ch,
        control_plane_as(actor),
        kind,
        payload,
        None,
    )
    .unwrap();
}
