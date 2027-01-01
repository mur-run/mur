//! Every reader of a HITL history must agree on whether a response closed its
//! request. They all call `surface::closes_request`, but each feeds it its own
//! data (index fold, channel listing, fleet rail, follow line), so one reader
//! drifting to a looser rule would show an approval as open in one place and
//! settled in another. This drives all four from the same on-disk history.

use super::{fleet_rail, follow};
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, EventKind};
use serde_json::json;
use tempfile::TempDir;

fn human() -> ChannelActor {
    ChannelActor::Human {
        name: "you".into(),
        key: None,
    }
}

fn agent() -> ChannelActor {
    ChannelActor::Agent { id: "qa".into() }
}

#[test]
fn all_four_readers_agree_on_whether_a_response_closed_the_request() {
    // (who wrote the response, its surface, does it close the request)
    let cases: Vec<(ChannelActor, &str, bool)> = vec![
        (human(), "cli", true),
        (human(), "hub", true),
        (human(), "ios", true),
        (ChannelActor::System, "auto", true),
        (ChannelActor::System, "policy", true),
        (human(), "auto", false),
        (human(), "policy", false),
        // an MCP elicitation answer is never a person: a headless client can
        // answer it on its own (#2638)
        (human(), "mcp", false),
        (agent(), "auto", false),
        (agent(), "policy", false),
        // only a Human closes on a human surface: the gate's authority check
        // rejects every other actor, and an agent never stands in for a person
        (ChannelActor::System, "cli", false),
        (ChannelActor::System, "hub", false),
        (ChannelActor::System, "ios", false),
        (ChannelActor::System, "mcp", false),
        (agent(), "cli", false),
        (agent(), "hub", false),
        (agent(), "ios", false),
        (agent(), "mcp", false),
        (ChannelActor::System, "reviewer", false),
        (human(), "shadow", false),
        (human(), "unknown", false),
        (human(), "", false),
    ];

    for (allow, (actor, surface, closes)) in [true, false]
        .into_iter()
        .flat_map(|a| cases.iter().cloned().map(move |c| (a, c)))
    {
        let label = format!("{actor:?} / {surface:?} / allow={allow}");
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let router = crate::channel_writer::plant_writer_identity(home);
        let svc = ChannelService::open(home).unwrap();
        let id = svc
            .create_for_agent("qa", mur_channel::service::ChannelOwner::Legacy)
            .unwrap()
            .id;
        let request = json!({
            "hitl_id": "h1", "action_hash": "x", "tier": "write", "tool_name": "bash",
            "tool_input": null, "step_or_call_id": "s1", "agent_id": "qa",
            "timeout_ms": 1000, "summary": "run it",
        });
        let response = json!({
            "hitl_id": "h1", "action_hash": "x", "allow": allow, "surface": surface,
        });
        svc.append(
            &id,
            agent(),
            EventKind::StateChange,
            json!({"to": "working"}),
            None,
        )
        .unwrap();
        svc.append(&id, agent(), EventKind::HitlRequest, request.clone(), None)
            .unwrap();
        // The gate's own copy: router-signed with a signed issue time. The
        // listing only shows a request `mur channel approve` would answer
        // (#2836); the fleet rail folds the member's own.
        let mut signed = request;
        signed["issued_at"] = json!(chrono::Utc::now());
        svc.append_signed(
            &id,
            &router,
            0,
            ChannelActor::System,
            EventKind::HitlRequest,
            signed,
            None,
        )
        .unwrap();
        let resp_ev = svc
            .append(&id, actor, EventKind::HitlResponse, response, None)
            .unwrap();
        let events = svc.load_events(&id).unwrap();

        // 1. the SQLite index fold
        let row = svc
            .list(10)
            .unwrap()
            .into_iter()
            .find(|r| r.id == id)
            .unwrap();
        assert_eq!(row.hitl_pending, !closes, "index: {label}");

        // 2. the pending-gate listing
        let open = crate::cmd::channel::pending_hitl_gates(home).unwrap().gates;
        assert_eq!(!open.is_empty(), !closes, "pending list: {label}");

        // 3. the fleet rail
        let rows = fleet_rail::fold_members(&events);
        let blocked = matches!(rows[0].state, fleet_rail::MemberState::Blocked { .. });
        assert_eq!(blocked, !closes, "fleet rail: {label}");

        // 4. the follow line
        let full = follow::summarize(&resp_ev, &id);
        // drop the "<who>: " author prefix, then compare the rest verbatim
        let line = full
            .split_once(": ")
            .map_or(full.as_str(), |(_, rest)| rest);
        if closes {
            // exact line, so `denied`, garbage or another id (`h10`) cannot pass
            let verdict = if allow { "approved" } else { "denied" };
            assert_eq!(line, format!("{verdict} h1 ({surface})"), "follow: {label}");
        } else {
            assert_eq!(
                line,
                format!("ignored h1 ({surface}): not a decision the gate honours, still waiting"),
                "follow: {label}"
            );
        }
    }
}
