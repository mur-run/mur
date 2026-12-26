//! A live follow says "still waiting" only when the log holds a request the
//! response names. Kept out of `follow.rs`, which is near the 800-line cap.

use std::time::Instant;

use super::follow::{Follow, FollowMode};
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, EventKind};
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
