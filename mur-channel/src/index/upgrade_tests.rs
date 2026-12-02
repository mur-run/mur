//! One-time rebuilds owed by a DB folded before `surface::closes_request`,
//! and again before it branched on the actor (`auto` / `policy` only from the
//! gate's `System`; nothing written by an `Agent`).
use super::*;
use tempfile::TempDir;

#[test]
fn a_db_folded_before_closes_request_owes_one_rebuild_then_settles() {
    owes_one_rebuild_without("hitl_closing_surface_fix_applied");
}

#[test]
fn a_db_folded_before_the_actor_check_owes_one_rebuild_then_settles() {
    owes_one_rebuild_without("hitl_closing_actor_fix_applied");
}

fn owes_one_rebuild_without(marker: &str) {
    let tmp = TempDir::new().unwrap();
    let store = ChannelStore::new(tmp.path());

    // A fresh DB owes its own first rebuild; pay it so the flag can only
    // come back from the missing marker below.
    let idx = ChannelIndex::open(tmp.path()).unwrap();
    idx.rebuild_if_pending(&store).unwrap();
    assert!(
        !idx.rebuild_pending().unwrap(),
        "a settled current DB owes nothing"
    );
    drop(idx);

    // Simulate the upgrade: the same DB minus the marker this fix added.
    let db = tmp
        .path()
        .join("index")
        .join("channels")
        .join("channels.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(&format!("ALTER TABLE channels DROP COLUMN {marker};"))
        .unwrap();

    let idx = ChannelIndex::open(tmp.path()).unwrap();
    assert!(
        idx.rebuild_if_pending(&store).unwrap().is_some(),
        "the missing marker must owe exactly one rebuild"
    );
    drop(idx);

    let idx = ChannelIndex::open(tmp.path()).unwrap();
    assert!(
        idx.rebuild_if_pending(&store).unwrap().is_none(),
        "once rebuilt, reopening must not owe another"
    );
}

#[test]
fn a_failed_actor_fix_rebuild_stays_owed_and_is_retried_after_the_marker_is_added() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let svc = crate::ChannelService::open(home).unwrap();
    svc.create_for_agent("mur", crate::service::ChannelOwner::Legacy)
        .unwrap();
    drop(svc);

    let db = home.join("index").join("channels").join("channels.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "ALTER TABLE channels DROP COLUMN hitl_closing_actor_fix_applied;
         UPDATE channels SET hitl_pending = 1;
         CREATE TRIGGER boom BEFORE INSERT ON channels
         BEGIN SELECT RAISE(FAIL, 'induced rebuild failure'); END;",
    )
    .unwrap();
    drop(conn);

    // First open adds the marker (its one chance) but the rebuild fails.
    let svc = crate::ChannelService::open(home).expect("a failed rebuild must not block open");
    assert!(svc.index().rebuild_pending().unwrap(), "still owed");
    // The channel has no gate, so the correct value is 0; the stale 1 left by
    // the old rule must survive a rebuild that did not complete.
    assert!(
        only_channel_hitl_pending(&svc),
        "a failed rebuild must leave the stale row untouched"
    );
    drop(svc);

    // Second open: the marker already exists, yet the debt must persist.
    let svc = crate::ChannelService::open(home).unwrap();
    assert!(
        svc.index().rebuild_pending().unwrap(),
        "the marker being present must not clear the debt"
    );
    drop(svc);

    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("DROP TRIGGER boom")
        .unwrap();
    let svc = crate::ChannelService::open(home).unwrap();
    assert!(!svc.index().rebuild_pending().unwrap(), "retry pays it");
    assert_eq!(svc.index().list(10).unwrap().len(), 1);
    assert!(
        !only_channel_hitl_pending(&svc),
        "the retried rebuild must re-derive hitl_pending from the log"
    );
}

fn only_channel_hitl_pending(svc: &crate::ChannelService) -> bool {
    let rows = svc.index().list(10).unwrap();
    assert_eq!(rows.len(), 1, "exactly one channel expected");
    rows[0].hitl_pending
}

#[test]
fn the_actor_fix_rebuild_reopens_a_gate_an_agent_cli_response_hid() {
    // The upgrade this marker owes: a DB folded under the surface-only rule
    // counted an agent-written `cli` response as settling the gate. The log
    // still holds the open gate, so the owed rebuild must show it pending.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let svc = crate::ChannelService::open(home).unwrap();
    let ch = svc
        .create_for_agent("mur", crate::service::ChannelOwner::Legacy)
        .unwrap();
    let agent = ChannelActor::Agent { id: "mur".into() };
    svc.append(
        &ch.id,
        agent.clone(),
        EventKind::HitlRequest,
        serde_json::json!({
            "hitl_id": "g1", "action_hash": "hash-g1", "tier": "write",
            "tool_name": "shell", "tool_input": {}, "step_or_call_id": "call-1",
            "agent_id": "mur", "timeout_ms": 0, "summary": "run it",
        }),
        None,
    )
    .unwrap();
    svc.append(
        &ch.id,
        agent,
        EventKind::HitlResponse,
        serde_json::json!({
            "hitl_id": "g1", "action_hash": "hash-g1", "allow": true,
            "surface": mur_common::hitl::surface::CLI_SURFACE,
        }),
        None,
    )
    .unwrap();
    assert!(
        only_channel_hitl_pending(&svc),
        "the current rule leaves an agent-answered gate open"
    );
    drop(svc);

    // Rewind to what the old rule folded: the gate settled, the channel
    // quiet, and no marker for the actor fix.
    let db = home.join("index").join("channels").join("channels.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "ALTER TABLE channels DROP COLUMN hitl_closing_actor_fix_applied;
             UPDATE channel_hitl SET responded = 1;
             UPDATE channels SET hitl_pending = 0;",
        )
        .unwrap();

    let svc = crate::ChannelService::open(home).unwrap();
    assert!(
        !svc.index().rebuild_pending().unwrap(),
        "the rebuild was paid"
    );
    assert!(
        only_channel_hitl_pending(&svc),
        "the rebuild must re-derive the gate as still waiting for a human"
    );
}
