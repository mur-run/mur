//! One-time rebuilds owed by a DB folded before `surface::closes_request`,
//! and again before it held `auto` / `policy` to the gate's `System` actor.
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
