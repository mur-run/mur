//! `fold_hitl` settles a gate exactly when `surface::closes_request` says
//! the response closed it: the index must branch on the event's actor, not
//! only on the surface string.

use super::*;
use chrono::Utc;
use mur_common::channel::{ChannelState, Goal};
use mur_common::hitl::surface::{
    AUTO_SURFACE, CLI_SURFACE, HUB_SURFACE, IOS_SURFACE, MCP_SURFACE, POLICY_SURFACE,
    REVIEWER_SURFACE, UNKNOWN_SURFACE,
};
use tempfile::TempDir;

fn human() -> ChannelActor {
    ChannelActor::Human {
        name: "me".into(),
        key: None,
    }
}

fn agent() -> ChannelActor {
    ChannelActor::Agent { id: "mur".into() }
}

fn system() -> ChannelActor {
    ChannelActor::System
}

fn channel(id: &str) -> Channel {
    let now = Utc::now();
    Channel {
        v: 1,
        id: id.into(),
        title: id.into(),
        goal: Goal::default(),
        state: ChannelState::Working,
        purpose: None,
        owner: human(),
        participants: vec![],
        created_at: now,
        updated_at: now,
    }
}

fn event(
    seq: u64,
    actor: ChannelActor,
    kind: EventKind,
    payload: serde_json::Value,
) -> ChannelEvent {
    ChannelEvent {
        seq,
        ts: Utc::now(),
        actor,
        kind,
        payload,
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    }
}

/// Fold one gate request (written by the gate's own agent) and one response
/// by `actor` on `surface`; return the channel's `hitl_pending`.
fn pending_after(actor: ChannelActor, surface: &str) -> bool {
    let tmp = TempDir::new().unwrap();
    let idx = ChannelIndex::open(tmp.path()).unwrap();
    idx.upsert(&channel("c1")).unwrap();
    idx.record_event(
        "c1",
        &event(
            0,
            agent(),
            EventKind::HitlRequest,
            serde_json::json!({
                "hitl_id": "g1", "action_hash": "hash-g1", "tier": "write",
                "tool_name": "shell", "tool_input": {}, "step_or_call_id": "call-1",
                "agent_id": "mur", "timeout_ms": 0, "summary": "run it",
            }),
        ),
    )
    .unwrap();
    idx.record_event(
        "c1",
        &event(
            1,
            actor,
            EventKind::HitlResponse,
            serde_json::json!({
                "hitl_id": "g1", "action_hash": "hash-g1", "allow": true, "surface": surface,
            }),
        ),
    )
    .unwrap();
    let row = &idx.list(10).unwrap()[0];
    // Both events must fold, or a skipped payload would pass vacuously.
    assert_eq!(row.last_seq, 1, "both events must actually fold");
    row.hitl_pending
}

#[test]
fn fold_hitl_agrees_with_closes_request_for_every_actor_and_surface() {
    // (surface, closes for Human, closes for System). An Agent never closes.
    const CASES: &[(&str, bool, bool)] = &[
        (CLI_SURFACE, true, false),
        (HUB_SURFACE, true, false),
        (IOS_SURFACE, true, false),
        (MCP_SURFACE, false, false),
        (AUTO_SURFACE, false, true),
        (POLICY_SURFACE, false, true),
        (REVIEWER_SURFACE, false, false),
        (UNKNOWN_SURFACE, false, false),
        ("shadow", false, false),
        ("CLI", false, false),
        ("", false, false),
    ];
    for &(surface, by_human, by_system) in CASES {
        for (who, actor, closes) in [
            ("human", human(), by_human),
            ("system", system(), by_system),
            ("agent", agent(), false),
        ] {
            // The index and the shared predicate must say the same thing.
            assert_eq!(
                mur_common::hitl::surface::closes_request(&actor, surface),
                closes,
                "closes_request({who}, {surface:?}) drifted from this table"
            );
            assert_eq!(
                pending_after(actor, surface),
                !closes,
                "{who} answering on {surface:?} must {} the gate",
                if closes { "close" } else { "leave open" }
            );
        }
    }
}

#[test]
fn an_agent_echoing_a_human_surface_does_not_hide_a_later_open_gate() {
    // The bug this guards: an agent writing `surface: "cli"` used to settle
    // the gate in the index, so the channel list stopped showing it pending
    // while the gate itself still waited for a human.
    assert!(pending_after(agent(), CLI_SURFACE));
    assert!(!pending_after(human(), CLI_SURFACE));
}
