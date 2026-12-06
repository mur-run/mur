//! Standing tier grants (P1b): a granted tier runs without a human but stays
//! audited, a human's denial outranks the grant, and an ungrantable tier is
//! ignored even when listed.

use super::test_support::{answer_human, req, request_ids};
use super::*;
use tempfile::TempDir;

fn write_policy(grant: bool) -> GatePolicy {
    GatePolicy {
        yes: false,
        unanswered: Unanswered::Defer,
        auto_approve_tiers: if grant {
            vec![RiskTier::Write]
        } else {
            Vec::new()
        },
    }
}

/// A granted tier runs without a human — but the run must stay answerable:
/// the auto-approval is recorded on the channel as a request+response pair,
/// so "what did this unattended run do without asking me?" has an answer.
#[tokio::test]
async fn granted_write_tier_runs_and_is_audited() {
    let tmp = TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    drop(svc);

    let mut r = req(RiskTier::Write);
    r.tool_input = serde_json::json!({ "cmd": "touch ./x" });
    let d = gate(
        tmp.path(),
        &ch.id,
        &r,
        &write_policy(true),
        None,
        Some("run-1"),
    )
    .await
    .unwrap();
    assert!(d.allow, "granted tier must not ask: {d:?}");
    assert!(!d.deferred);

    let svc = ChannelService::open(tmp.path()).unwrap();
    let responses: Vec<HitlResponse> = svc
        .load_events(&ch.id)
        .unwrap()
        .iter()
        .filter(|e| e.kind == EventKind::HitlResponse)
        .filter_map(|e| serde_json::from_value(e.payload.clone()).ok())
        .collect();
    assert_eq!(
        responses.len(),
        1,
        "the auto-approval must be on the channel"
    );
    assert!(responses[0].allow);
    assert!(
        responses[0].reason.contains("pre-approved"),
        "reason must say WHERE the authority came from: {:?}",
        responses[0].reason
    );
}

/// A human's explicit "no" to THIS action outranks a standing grant for its
/// tier — a decision someone actually made beats a blanket one made in
/// advance.
#[tokio::test]
async fn a_human_denial_outranks_a_tier_grant() {
    let tmp = TempDir::new().unwrap();
    let _router = crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    drop(svc);

    // Ask under a no-grant policy, and get denied.
    gate(
        tmp.path(),
        &ch.id,
        &req(RiskTier::Write),
        &write_policy(false),
        None,
        Some("run-1"),
    )
    .await
    .unwrap();
    let id = request_ids(tmp.path(), &ch.id).pop().unwrap();
    answer_human(tmp.path(), &ch.id, &id, false);

    // Same action, now under a write grant.
    let d = gate(
        tmp.path(),
        &ch.id,
        &req(RiskTier::Write),
        &write_policy(true),
        None,
        Some("run-2"),
    )
    .await
    .unwrap();
    assert!(!d.allow, "the human said no; the grant must not override");
}

/// The ceiling is enforced inside the gate too, so a hand-edited
/// fleet.yaml that skipped validation still cannot grant `destructive`.
#[tokio::test]
async fn an_ungrantable_tier_is_ignored_even_if_listed() {
    let tmp = TempDir::new().unwrap();
    crate::channel_writer::plant_writer_identity(tmp.path());
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    drop(svc);

    let policy = GatePolicy {
        yes: false,
        unanswered: Unanswered::Defer,
        auto_approve_tiers: vec![RiskTier::Destructive],
    };
    let d = gate(
        tmp.path(),
        &ch.id,
        &req(RiskTier::Destructive),
        &policy,
        None,
        Some("run-1"),
    )
    .await
    .unwrap();
    assert!(
        d.deferred && !d.allow,
        "destructive must still wait for a person, not honor the config line"
    );
}
