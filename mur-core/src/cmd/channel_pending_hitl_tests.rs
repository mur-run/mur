use super::*;
use chrono::Utc;
use mur_common::channel::ChannelActor;

fn hitl_request_event(seq: u64, hitl_id: &str) -> ChannelEvent {
    let req = HitlRequest {
        hitl_id: hitl_id.to_string(),
        action_hash: "deadbeef".into(),
        tier: RiskTier::Write,
        tool_name: "fs_write".into(),
        tool_input: serde_json::json!({}),
        step_or_call_id: "step-1".into(),
        agent_id: "buildy".into(),
        timeout_ms: 60_000,
        summary: "write config.yaml".into(),
        issued_at: Some(chrono::Utc::now()),
    };
    ChannelEvent {
        seq,
        ts: Utc::now(),
        actor: ChannelActor::System,
        kind: EventKind::HitlRequest,
        payload: serde_json::to_value(&req).unwrap(),
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    }
}

fn hitl_response_event(seq: u64, hitl_id: &str) -> ChannelEvent {
    let resp = HitlResponse {
        hitl_id: hitl_id.to_string(),
        action_hash: "deadbeef".into(),
        allow: true,
        reason: String::new(),
        surface: "cli".into(),
        issued_at: Some(chrono::Utc::now()),
        label: None,
    };
    ChannelEvent {
        seq,
        ts: Utc::now(),
        actor: ChannelActor::local_human(),
        kind: EventKind::HitlResponse,
        payload: serde_json::to_value(&resp).unwrap(),
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    }
}

fn write_events_jsonl(mur_home: &Path, channel_id: &str, events: &[ChannelEvent]) {
    let dir = mur_home.join("channels").join(channel_id);
    std::fs::create_dir_all(&dir).unwrap();
    let mut body = String::new();
    for e in events {
        body.push_str(&serde_json::to_string(e).unwrap());
        body.push('\n');
    }
    std::fs::write(dir.join("events.jsonl"), body).unwrap();
}

#[test]
fn unresolved_gate_included_resolved_gate_excluded() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();

    // Channel A: one unresolved request.
    write_events_jsonl(home, "chan-a", &[hitl_request_event(1, "hitl-open")]);
    // Channel B: a request later resolved by a matching response.
    write_events_jsonl(
        home,
        "chan-b",
        &[
            hitl_request_event(1, "hitl-closed"),
            hitl_response_event(2, "hitl-closed"),
        ],
    );

    let gates = pending_hitl_gates(home).unwrap();
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].hitl_id, "hitl-open");
    assert_eq!(gates[0].channel_id, "chan-a");
    assert_eq!(gates[0].agent, "buildy");
    assert_eq!(gates[0].risk, RiskTier::Write);
}

/// An unreadable channel must not take a waiting approval down with it in
/// silence. The gate in the healthy channel still lists, and the failure
/// is warned — a listing that quietly shrinks is indistinguishable from
/// "nothing is waiting".
///
/// Unix-only because it needs a genuine read fault: `load_events` drops
/// unparseable LINES silently (`filter_map(.ok())`), so a corrupt line is
/// not an `Err` — only an unreadable file is.
#[cfg(unix)]
#[test]
fn an_unreadable_channel_is_warned_not_silently_skipped() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();

    // One healthy channel with a gate still waiting.
    write_events_jsonl(home, "chan-good", &[hitl_request_event(1, "hitl-open")]);
    // One channel whose log exists but cannot be read.
    write_events_jsonl(home, "chan-bad", &[hitl_request_event(1, "hitl-hidden")]);
    let bad_log = home.join("channels").join("chan-bad").join("events.jsonl");
    std::fs::set_permissions(&bad_log, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_to_string(&bad_log).is_ok() {
        // Running as root, or a filesystem that ignores the mode bits.
        return;
    }

    let (gates, logged) = mur_test_log::capture(tracing::Level::WARN, || pending_hitl_gates(home));
    let gates = gates.unwrap();

    assert_eq!(
        gates.len(),
        1,
        "the unreadable neighbour must not hide the healthy channel's gate"
    );
    assert_eq!(gates[0].hitl_id, "hitl-open");

    assert!(
        logged.contains("chan-bad"),
        "the unreadable channel must be named in a warning, not silently skipped: {logged}"
    );
}

#[test]
fn unresolved_gates_in_pure_helper() {
    let events = vec![
        hitl_request_event(1, "hitl-open"),
        hitl_request_event(2, "hitl-closed"),
        hitl_response_event(3, "hitl-closed"),
    ];
    let gates = unresolved_gates_in("chan-x", &events);
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].hitl_id, "hitl-open");
}

#[test]
fn a_response_the_gate_ignores_leaves_the_gate_unresolved() {
    // `auto` / `policy` settle only as the gate's own `System` record.
    let system = || ChannelActor::System;
    let human = ChannelActor::local_human;
    for (actor, surface, still_open) in [
        (human(), "reviewer", true),
        (human(), "shadow", true),
        (human(), "unknown", true),
        (human(), "", true),
        (human(), "auto", true),
        (human(), "policy", true),
        (system(), "auto", false),
        (system(), "policy", false),
        (system(), "reviewer", true),
        (human(), "hub", false),
    ] {
        let mut resp = hitl_response_event(2, "h");
        resp.actor = actor;
        let mut p: HitlResponse = serde_json::from_value(resp.payload.clone()).unwrap();
        p.surface = surface.into();
        resp.payload = serde_json::to_value(&p).unwrap();
        let gates = unresolved_gates_in("c", &[hitl_request_event(1, "h"), resp]);
        assert_eq!(gates.len() == 1, still_open, "surface {surface:?}");
    }
}
