//! Only the human settles a gate (#1764).
//!
//! The router key signs three kinds of `HitlResponse`: the human's answer
//! (`mur channel approve`, the phone — actor `Human`) and the gate's own
//! `--yes` / tier-grant audit record (actor `System`). `scan_prior` matches on
//! `action_hash` with a 7-day TTL, so if the audit record counted as a
//! decision, one `--yes` run would silently approve every later run of the
//! same action — including runs without `--yes`.

use super::test_support::{answer_signed, control_plane_as, destructive, request_ids, unattended};
use super::*;
use mur_common::channel::ChannelActor;
use tempfile::TempDir;

/// `--yes` at a terminal — the only mode in which it auto-approves.
fn interactive_yes() -> GatePolicy {
    GatePolicy {
        yes: true,
        unanswered: Unanswered::Wait,
        auto_approve_tiers: vec![],
    }
}

/// Allow `hitl_id` with the router's key, speaking as `actor`.
fn answer_as(home: &Path, ch: &str, hitl_id: &str, actor: ChannelActor) {
    answer_signed(home, ch, hitl_id, true, "cli", control_plane_as(actor));
}

/// `--yes` is "Interactive/explicit only" (`GatePolicy::yes`). Its audit
/// record must not stand in for a human answer on the next run.
#[tokio::test]
async fn a_yes_audit_record_does_not_approve_a_later_run_without_yes() {
    let tmp = TempDir::new().unwrap();
    let _router = crate::channel_writer::plant_writer_identity(tmp.path());
    let ch = ChannelService::open(tmp.path())
        .unwrap()
        .create_for_workflow("g", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();

    let first = gate(
        tmp.path(),
        &ch.id,
        &destructive(),
        &interactive_yes(),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        first.allow,
        "precondition: --yes approves this run: {first:?}"
    );

    let second = gate(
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
        !second.allow && second.deferred,
        "a later run without --yes must ask a human: {second:?}"
    );
    // It asks afresh rather than pointing at the --yes request, which every
    // listing already shows as answered — nobody would ever see it.
    let ids = request_ids(tmp.path(), &ch.id);
    assert_eq!(ids.len(), 2, "a new request is parked: {ids:?}");
    assert_eq!(second.hitl_id.as_deref(), ids.last().map(String::as_str));
}

/// The general form: a router-signed answer from the `System` actor is not
/// the human's, whoever holds the key.
#[tokio::test]
async fn a_router_signed_system_answer_does_not_release_the_gate() {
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
    answer_as(tmp.path(), &ch.id, &id, ChannelActor::System);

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
    assert!(!next.allow, "a System answer released the gate: {next:?}");
}

/// The control: the same answer from the human does release it.
#[tokio::test]
async fn a_router_signed_human_answer_still_releases_the_gate() {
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
    answer_as(tmp.path(), &ch.id, &id, ChannelActor::local_human());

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
    assert!(next.allow, "the human's answer must release: {next:?}");
}
