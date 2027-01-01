use super::*;

fn agent_event(seq: u64, id: &str, text: &str) -> ChannelEvent {
    ChannelEvent {
        seq,
        ts: chrono::Utc::now(),
        actor: ChannelActor::Agent { id: id.into() },
        kind: mur_common::channel::EventKind::Note,
        payload: serde_json::json!({ "text": text }),
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    }
}

fn sys_event(seq: u64, text: &str) -> ChannelEvent {
    ChannelEvent {
        seq,
        ts: chrono::Utc::now(),
        actor: ChannelActor::System,
        kind: mur_common::channel::EventKind::Note,
        payload: serde_json::json!({ "text": text }),
        idempotency_key: None,
        sig: None,
        key_version: None,
        prev_hash: None,
    }
}

#[test]
fn final_synthesis_always_has_exactly_one_terminal_marker() {
    assert_eq!(
        finalize_synthesis("answer", "RESEARCH_COMPLETE"),
        "answer\n\nRESEARCH_COMPLETE"
    );
    assert_eq!(
        finalize_synthesis("answer\nRESEARCH_COMPLETE\n", "RESEARCH_COMPLETE"),
        "answer\nRESEARCH_COMPLETE"
    );
}

#[test]
fn synthesis_prompt_requires_report_and_own_line_marker() {
    let prompt = build_synthesis_prompt("What changed?", "RESEARCH_COMPLETE", "worker evidence");
    assert!(prompt.contains("What changed?"));
    assert!(prompt.contains("worker evidence"));
    assert!(prompt.contains("final cited answer"));
    assert!(prompt.contains("\nRESEARCH_COMPLETE\n"));
    assert!(prompt.contains("last non-blank line"));
}

#[test]
fn channel_has_marker_matches_member_events_after_baseline() {
    let evs = vec![
        // System goal event MENTIONS the token — must NOT self-trigger.
        sys_event(1, "goal: emit DONE_TOKEN when finished"),
        agent_event(2, "qa", "still working"),
        agent_event(3, "pm", "all green\nDONE_TOKEN"), // sentinel on its own line
    ];
    // a member emitted the marker as a sentinel after baseline 0 → converged
    assert!(channel_has_marker(&evs, "DONE_TOKEN", 0));
    // baseline at seq 3 excludes this-run events → not converged (stale-run guard)
    assert!(!channel_has_marker(&evs, "DONE_TOKEN", 3));
    // the System goal event alone never counts (Agent-authored only)
    assert!(!channel_has_marker(&evs[..1], "DONE_TOKEN", 0));
    // absent marker
    assert!(!channel_has_marker(&evs, "NOT_PRESENT", 0));
}

#[test]
fn channel_has_marker_rejects_prose_mentions_of_the_marker() {
    // The marker is fanned out to members in the goal, so prose that quotes
    // or negates it must NOT converge — only a deliberate own-line sentinel.
    let planning = vec![agent_event(
        2,
        "qa",
        "I will emit DONE_TOKEN when tests pass",
    )];
    assert!(!channel_has_marker(&planning, "DONE_TOKEN", 0));
    let negated = vec![agent_event(2, "qa", "DONE_TOKEN not yet emitted")];
    assert!(!channel_has_marker(&negated, "DONE_TOKEN", 0));
    let embedded = vec![agent_event(2, "qa", "see ABANDONED_TOKENS below")];
    assert!(!channel_has_marker(&embedded, "DONE_TOKEN", 0));
    // but a trailing-whitespace sentinel line still converges (trimmed)
    let sentinel = vec![agent_event(2, "qa", "done:\n  DONE_TOKEN  ")];
    assert!(channel_has_marker(&sentinel, "DONE_TOKEN", 0));
}

#[test]
fn a_thin_synthesis_is_not_a_report() {
    use super::synth::{DEFAULT_MIN_SYNTHESIS_CHARS as MIN, is_substantive};
    const M: &str = "RESEARCH_COMPLETE";
    assert!(!is_substantive("", M, MIN));
    assert!(!is_substantive("let me read a few sources first", M, MIN));
    // A marker the router wrote itself adds no substance.
    assert!(!is_substantive(M, M, MIN));
    let long = "x".repeat(MIN);
    assert!(is_substantive(&long, M, MIN));
    assert!(!is_substantive(&long[1..], M, MIN));
}

/// The case the fix for a refused schedule warns about (#3312): the report is
/// right but short, and only a fleet with the length check off ends on it.
#[test]
fn a_short_report_ends_the_run_only_with_the_length_check_off() {
    use super::synth::{Reply, compose_report, min_synthesis_chars};
    let ends = |min: &str| {
        let fleet: Fleet = serde_yaml_ng::from_str(&format!(
            "name: f\nchannel_id: c\nloop: {{done_when: 'marker:DONE'{min}}}\n"
        ))
        .unwrap();
        let mut ask = |_: &str| {
            let reply = Reply::Whole("All tests pass.\nDONE".to_string());
            Ok((reply, Default::default()))
        };
        let (report, _) = compose_report(
            &mut ask,
            "goal",
            "DONE",
            "evidence",
            min_synthesis_chars(&fleet),
            &|| false,
            &|_| {},
        )
        .unwrap();
        channel_has_marker(&[agent_event(1, "router", &report)], "DONE", 0)
    };
    assert!(!ends(""));
    assert!(ends(", min_synthesis_chars: 0"));
}

#[test]
fn the_synthesis_threshold_follows_the_fleet() {
    use super::synth::{DEFAULT_MIN_SYNTHESIS_CHARS, is_substantive, min_synthesis_chars};
    let mut f: mur_common::fleet::Fleet =
        serde_yaml_ng::from_str("name: f\nchannel_id: c\nloop:\n  trigger: manual\n").unwrap();
    assert_eq!(
        min_synthesis_chars(&f),
        DEFAULT_MIN_SYNTHESIS_CHARS,
        "unset → default"
    );

    f = serde_yaml_ng::from_str(
        "name: f\nchannel_id: c\nloop:\n  trigger: manual\n  min_synthesis_chars: 1500\n",
    )
    .unwrap();
    assert_eq!(min_synthesis_chars(&f), 1500);
    assert!(!is_substantive(&"x".repeat(1499), "DONE", 1500));

    // 0 turns the check off: even an empty reply may converge.
    assert!(is_substantive("", "DONE", 0));

    // Unset stays out of the YAML, so existing fleet files are not rewritten.
    f.loop_cfg.as_mut().unwrap().min_synthesis_chars = None;
    let yaml = serde_yaml_ng::to_string(&f).unwrap();
    assert!(!yaml.contains("min_synthesis_chars"), "{yaml}");
}
