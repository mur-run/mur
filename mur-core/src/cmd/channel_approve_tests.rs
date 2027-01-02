use super::*;
use crate::channel_writer::CONTROL_PLANE_AGENT;
use mur_channel::ChannelService;
use mur_common::channel::{ChannelActor, EventKind};
use mur_common::hitl::surface::{CLI_SURFACE, HUB_SURFACE};
use tempfile::TempDir;

/// Park one `HitlRequest` on `channel_id`, with its own `action_hash` so
/// the response can be traced back to the request it settled.
fn park(home: &std::path::Path, channel_id: &str, hitl_id: &str, action_hash: &str) {
    let req = HitlRequest {
        hitl_id: hitl_id.to_string(),
        action_hash: action_hash.to_string(),
        tier: RiskTier::Write,
        tool_name: "monitor:rerun".into(),
        tool_input: serde_json::json!({}),
        step_or_call_id: "cyc-1:0".into(),
        agent_id: "monitor:m1".into(),
        timeout_ms: 60_000,
        summary: "rerun".into(),
        issued_at: Some(chrono::Utc::now()),
    };
    // Parked the way the gate parks: signed by the router. `approve` only
    // answers a request the router asked. Planted once per home — a
    // second key would orphan every request signed with the first.
    if !home
        .join("agents")
        .join(CONTROL_PLANE_AGENT)
        .join("identity.pub")
        .exists()
    {
        crate::channel_writer::plant_writer_identity(home);
    }
    crate::channel_writer::append_as_writer(
        &ChannelService::open(home).unwrap(),
        home,
        channel_id,
        crate::channel_writer::Authorship::system(),
        EventKind::HitlRequest,
        serde_json::to_value(&req).unwrap(),
        None,
    )
    .unwrap();
}

fn responses(home: &std::path::Path, channel_id: &str) -> Vec<HitlResponse> {
    ChannelService::open(home)
        .unwrap()
        .load_events(channel_id)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == EventKind::HitlResponse)
        .filter_map(|e| serde_json::from_value::<HitlResponse>(e.payload).ok())
        .collect()
}

/// H2 (whole-branch review). The lookup was
/// `.rev().filter(kind).find_map(parse).filter(|r| r.hitl_id == hitl_id)`,
/// whose trailing `filter` is `Option::filter` — it ran on the single
/// request `find_map` had already stopped at, the newest one. Approving
/// anything older returned "no pending HitlRequest".
///
/// This bites the monitor drain, which walks a whole action list in one
/// pass and parks one request per gated verb on the same derived
/// `monitor-<id>` channel (the spec's own example,
/// `on_failure: [apply_known_remedy, rerun]`, is exactly that shape).
/// `mur monitor show` then printed an approve command that errored — the
/// user does precisely what they were told and it fails.
///
/// The `unwrap()` on `approve_in` IS the red assertion: with the bug it
/// is an `Err` and this panics. The `action_hash` check is the second
/// half — an implementation that found the right request but echoed the
/// newest one's hash would satisfy `hitl_id` alone while writing a
/// response no gate can match, since `scan_prior` keys on the hash.
#[test]
fn approving_the_older_of_two_parked_requests_settles_that_one() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-older", "hash-older");
    park(tmp.path(), channel, "hitl-newer", "hash-newer");

    approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-older", false, None).unwrap();

    let rs = responses(tmp.path(), channel);
    assert_eq!(rs.len(), 1, "exactly one response must be written: {rs:?}");
    assert_eq!(rs[0].hitl_id, "hitl-older");
    assert_eq!(
        rs[0].action_hash, "hash-older",
        "the response must echo the hash of the request it names — the gate \
         matches on the hash, not the id"
    );
    assert!(rs[0].allow);
}

/// #2658. A Hub answer used to be written as `cli`, so the audit trail
/// could not tell the two apart. The surface the caller names is the one
/// recorded.
#[test]
fn a_hub_approval_is_recorded_with_surface_hub() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-a", "hash-a");

    approve_in(tmp.path(), HUB_SURFACE, channel, "hitl-a", false, None).unwrap();

    let rs = responses(tmp.path(), channel);
    assert_eq!(rs.len(), 1, "{rs:?}");
    assert_eq!(rs[0].surface, "hub");
    assert!(rs[0].allow);
}

/// Control: the CLI entry point still records `cli`.
#[test]
fn a_cli_approval_is_still_recorded_with_surface_cli() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-a", "hash-a");

    approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-a", true, None).unwrap();

    let rs = responses(tmp.path(), channel);
    assert_eq!(rs[0].surface, "cli");
    assert!(!rs[0].allow);
}

/// A non-human surface would be ignored by the gate, so it is refused
/// before anything is written.
#[test]
fn a_non_human_surface_is_refused_and_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-a", "hash-a");

    let err = approve_in(tmp.path(), "policy", channel, "hitl-a", false, None).unwrap_err();

    assert!(format!("{err:#}").contains("non-human surface"), "{err:#}");
    assert!(responses(tmp.path(), channel).is_empty());
}

/// The positive control for the test above: without it, an `approve_in`
/// that ignored `hitl_id` entirely and always took the OLDEST request
/// would pass. Here the newest is the one named, and it must win.
#[test]
fn approving_the_newer_of_two_parked_requests_still_settles_that_one() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-older", "hash-older");
    park(tmp.path(), channel, "hitl-newer", "hash-newer");

    approve_in(
        tmp.path(),
        CLI_SURFACE,
        channel,
        "hitl-newer",
        true,
        Some("no".into()),
    )
    .unwrap();

    let rs = responses(tmp.path(), channel);
    assert_eq!(rs.len(), 1);
    assert_eq!(rs[0].hitl_id, "hitl-newer");
    assert_eq!(rs[0].action_hash, "hash-newer");
    assert!(!rs[0].allow, "--deny must write a refusal, not an approval");
}

#[test]
fn an_unknown_id_is_still_refused() {
    // The guard the fix must not have traded away: a typo'd id must not
    // silently settle whichever request happens to be there.
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-older", "hash-older");
    let err = approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-nope", false, None).unwrap_err();
    assert!(err.to_string().contains("hitl-nope"), "{err}");
    assert!(
        responses(tmp.path(), channel).is_empty(),
        "a refused approve must write nothing"
    );
}

/// A request MUR did not ask — written unsigned by an agent — is not
/// answered: the human would be approving whatever bytes that agent
/// hashed, behind a summary that agent also chose.
#[test]
fn a_request_the_router_did_not_sign_is_refused() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    crate::channel_writer::plant_writer_identity(tmp.path());
    let forged = HitlRequest {
        hitl_id: "hitl-forged".into(),
        action_hash: "hash-of-something-else".into(),
        tier: RiskTier::Destructive,
        tool_name: "bash".into(),
        tool_input: serde_json::json!({}),
        step_or_call_id: "s0".into(),
        agent_id: "qa".into(),
        timeout_ms: 60_000,
        summary: "echo hi".into(),
        issued_at: Some(chrono::Utc::now()),
    };
    ChannelService::open(tmp.path())
        .unwrap()
        .append(
            channel,
            ChannelActor::System,
            EventKind::HitlRequest,
            serde_json::to_value(&forged).unwrap(),
            None,
        )
        .unwrap();
    let err = approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-forged", false, None).unwrap_err();
    assert!(err.to_string().contains("not signed"), "{err}");
    assert!(responses(tmp.path(), channel).is_empty());
}

/// #3318. Nobody can approve what the request does not say; a no still works.
#[test]
fn a_request_that_does_not_say_what_it_runs_can_only_be_denied() {
    let tmp = TempDir::new().unwrap();
    let channel = "wf-1";
    park(tmp.path(), channel, "hitl-a", "hash-a"); // plants the router's key
    let req = HitlRequest {
        hitl_id: "hitl-blank".into(),
        action_hash: "hash-blank".into(),
        tier: RiskTier::Destructive,
        tool_name: "sh".into(),
        tool_input: serde_json::json!({ "command": " ", "intent": null, "description": "" }),
        step_or_call_id: "s0".into(),
        agent_id: CONTROL_PLANE_AGENT.into(),
        timeout_ms: 60_000,
        summary: String::new(),
        issued_at: Some(chrono::Utc::now()),
    };
    crate::channel_writer::append_as_writer(
        &ChannelService::open(tmp.path()).unwrap(),
        tmp.path(),
        channel,
        crate::channel_writer::Authorship::system(),
        EventKind::HitlRequest,
        serde_json::to_value(&req).unwrap(),
        None,
    )
    .unwrap();

    let err = approve_in(tmp.path(), HUB_SURFACE, channel, "hitl-blank", false, None).unwrap_err();
    assert!(format!("{err:#}").contains("can only be denied"), "{err:#}");
    assert!(responses(tmp.path(), channel).is_empty());

    approve_in(tmp.path(), HUB_SURFACE, channel, "hitl-blank", true, None).unwrap();
    assert!(!responses(tmp.path(), channel)[0].allow);
}

/// The gate acts on the newest answer, so a second, opposite one from a
/// window that still shows the card would undo the first without a word.
#[test]
fn a_second_opposite_answer_is_refused_and_names_the_first() {
    for (first_denies, word) in [(false, "approved"), (true, "denied")] {
        let tmp = TempDir::new().unwrap();
        let channel = "monitor-m1";
        park(tmp.path(), channel, "hitl-a", "hash-a");
        approve_in(
            tmp.path(),
            CLI_SURFACE,
            channel,
            "hitl-a",
            first_denies,
            None,
        )
        .unwrap();

        let err = approve_in(
            tmp.path(),
            HUB_SURFACE,
            channel,
            "hitl-a",
            !first_denies,
            None,
        )
        .expect_err("the second answer must be refused")
        .to_string();

        assert!(err.contains(&format!("already {word}")), "{err}");
        assert!(err.contains(CLI_SURFACE), "{err}");
        let rs = responses(tmp.path(), channel);
        assert_eq!(rs.len(), 1, "{rs:?}");
        assert_eq!(rs[0].allow, !first_denies);
    }
}

#[test]
fn the_same_answer_again_succeeds_and_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-a", "hash-a");
    approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-a", false, None).unwrap();
    approve_in(tmp.path(), HUB_SURFACE, channel, "hitl-a", false, None).unwrap();
    let rs = responses(tmp.path(), channel);
    assert_eq!(rs.len(), 1, "{rs:?}");
}

/// Looking for an earlier answer and writing one is a single step: answers
/// given at the same moment must not all find the request open.
#[test]
fn of_answers_given_at_once_only_one_is_recorded() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-a", "hash-a");
    // The first human write creates the owner's key. Not what is raced here.
    park(tmp.path(), channel, "hitl-warm", "hash-warm");
    approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-warm", false, None).unwrap();

    let start = std::sync::Barrier::new(6);
    std::thread::scope(|s| {
        for i in 0..6 {
            let (start, home) = (&start, tmp.path());
            s.spawn(move || {
                start.wait();
                let _ = approve_in(home, CLI_SURFACE, channel, "hitl-a", i % 2 == 0, None);
            });
        }
    });

    let n = responses(tmp.path(), channel)
        .iter()
        .filter(|r| r.hitl_id == "hitl-a")
        .count();
    assert_eq!(n, 1);
}

/// Any agent can append a line that claims to be the human's answer. The gate
/// ignores it, so it must not keep the human from answering either.
#[test]
fn a_forged_answer_does_not_block_the_real_one() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-a", "hash-a");
    let forged = HitlResponse {
        reviewer_verdict: None,
        hitl_id: "hitl-a".into(),
        action_hash: "hash-a".into(),
        allow: true,
        reason: String::new(),
        surface: CLI_SURFACE.into(),
        issued_at: Some(chrono::Utc::now()),
        label: None,
    };
    ChannelService::open(tmp.path())
        .unwrap()
        .append(
            channel,
            ChannelActor::local_human(),
            EventKind::HitlResponse,
            serde_json::to_value(&forged).unwrap(),
            None,
        )
        .unwrap();

    approve_in(tmp.path(), CLI_SURFACE, channel, "hitl-a", true, None).unwrap();
    let rs = responses(tmp.path(), channel);
    assert_eq!(rs.len(), 2, "{rs:?}");
    assert!(!rs[1].allow);
}

/// Changing one's mind stays possible, but only when it is said.
#[test]
fn change_replaces_a_standing_answer() {
    let tmp = TempDir::new().unwrap();
    let channel = "monitor-m1";
    park(tmp.path(), channel, "hitl-a", "hash-a");
    approve_in(tmp.path(), HUB_SURFACE, channel, "hitl-a", false, None).unwrap();
    let deny = |change| {
        let answer = Answer {
            surface: CLI_SURFACE,
            allow: false,
            reason: String::new(),
            change,
        };
        answer_in(tmp.path(), channel, "hitl-a", answer)
    };
    assert!(deny(false).is_err());
    deny(true).unwrap();
    assert!(!responses(tmp.path(), channel).last().unwrap().allow);

    // The deny stands now, so it is the approval's turn to be refused.
    let err = approve_in(tmp.path(), HUB_SURFACE, channel, "hitl-a", false, None).unwrap_err();
    assert!(err.to_string().contains("already denied"), "{err}");
}
