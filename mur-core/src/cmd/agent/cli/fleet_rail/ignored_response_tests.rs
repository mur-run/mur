use super::*;
use serde_json::json;

fn ev(seq: u64, actor: ChannelActor, kind: EventKind, payload: serde_json::Value) -> ChannelEvent {
    ChannelEvent {
        seq,
        ts: DateTime::parse_from_rfc3339("2026-07-29T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc),
        actor,
        kind,
        payload,
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    }
}

fn blocked_then_response(surface: &str) -> Vec<MemberRow> {
    blocked_then_response_by(
        ChannelActor::Human {
            name: "x".into(),
            key: None,
        },
        surface,
    )
}

fn blocked_then_response_by(responder: ChannelActor, surface: &str) -> Vec<MemberRow> {
    let agent = ChannelActor::Agent { id: "qa".into() };
    let req = json!({"hitl_id": "h1", "tool_name": "bash", "summary": "x", "action_hash": "x", "tier": "write"});
    let evs = vec![
        ev(
            1,
            agent.clone(),
            EventKind::StateChange,
            json!({"to": "working"}),
        ),
        ev(2, agent, EventKind::HitlRequest, req),
        ev(
            3,
            responder,
            EventKind::HitlResponse,
            json!({"hitl_id": "h1", "allow": true, "surface": surface}),
        ),
    ];
    fold_members(&evs)
}

#[test]
fn a_response_the_gate_ignores_leaves_the_member_blocked() {
    // `auto` / `policy` from anyone but the gate's own `System` record.
    for s in ["reviewer", "shadow", "unknown", "", "auto", "policy"] {
        let rows = blocked_then_response(s);
        assert!(
            matches!(rows[0].state, MemberState::Blocked { .. }),
            "surface {s:?}"
        );
    }
}

#[test]
fn a_response_the_gate_honours_unblocks_the_member() {
    let rows = blocked_then_response("cli");
    assert!(matches!(rows[0].state, MemberState::Working { .. }));
    for s in ["auto", "policy"] {
        let rows = blocked_then_response_by(ChannelActor::System, s);
        assert!(
            matches!(rows[0].state, MemberState::Working { .. }),
            "surface {s:?}"
        );
    }
}
