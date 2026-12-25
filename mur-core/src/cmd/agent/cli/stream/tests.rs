//! `tests`, moved out of `stream.rs` for CLAUDE.md §4's 800-line rule.
//! Pure movement: dedented by one level, nothing else.

use super::*;

#[test]
fn hitl_respond_params_always_carry_a_surface() {
    // The defect this guards: the CLI used to send only hitl_id and allow,
    // so the runtime defaulted the surface to "unknown" and the signed
    // channel could not say which surface answered.
    for (allow, surface) in [(true, "cli"), (false, "cli"), (true, "auto")] {
        let p = hitl_respond_params("h-1", allow, surface, "shown");
        assert_eq!(p["hitl_id"], "h-1");
        assert_eq!(p["allow"], allow);
        assert_eq!(
            p["surface"], surface,
            "surface must be sent verbatim, never dropped"
        );
        assert!(
            !p["surface"].is_null(),
            "a missing surface is recorded as \"unknown\" by the runtime"
        );
    }
}

/// Each call of a batch is hashed as the runtime sent it, so an answer to one
/// cannot pass for an answer to another.
#[test]
fn a_request_keeps_the_hash_of_the_call_it_shows() {
    use mur_common::hitl::shown::of_call;
    let calls = [
        json!({"hitl_id": "h1", "tool_name": "bash", "tool_input": {"command": "ls"}, "risk": "read"}),
        json!({"hitl_id": "h2", "tool_name": "bash", "tool_input": {"command": "rm -rf /"}}),
    ];
    let reqs = HitlRequest::from_params(json!({"hitl_id": "h1", "calls": calls}));
    let got: Vec<_> = reqs.iter().map(|r| r.shown.clone()).collect();
    assert_eq!(got, [of_call(&calls[0]), of_call(&calls[1])]);
    assert_ne!(got[0], got[1]);
}

#[test]
fn build_params_threads_context() {
    let p = build_params("hi", "t-2", Some("t-1"), None, None, None);
    assert_eq!(p["message"]["parts"][0]["text"], "hi");
    assert_eq!(p["task_id"], "t-2");
    assert_eq!(p["context"]["task_id"], "t-1");
}

#[test]
fn build_params_carries_cwd_as_context_on_every_turn() {
    let dir = Path::new("/Users/x/Projects/ho-me");
    let first = build_params("hi", "t-1", None, None, Some(dir), None);
    assert_eq!(first["context"]["cwd"], "/Users/x/Projects/ho-me");
    assert!(first["context"].get("task_id").is_none());
    let later = build_params("hi", "t-2", Some("t-1"), None, Some(dir), None);
    assert_eq!(later["context"]["cwd"], "/Users/x/Projects/ho-me");
    assert_eq!(later["context"]["task_id"], "t-1");
    assert!(
        !first["message"]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("working directory"),
        "the path is structured context, not prose in the message"
    );
}

#[test]
fn build_params_first_turn_has_no_context() {
    let p = build_params("hi", "t-1", None, None, None, None);
    assert!(p.get("context").is_none());
}

/// at-mention C1: a channel turn names its conversation and the seq of the
/// user event it answers; a turn without one sends neither (today's keying).
#[test]
fn build_params_carries_channel_id_and_seq() {
    let p = build_params("hi", "t-1", None, None, None, Some(("ch-1", 7)));
    assert_eq!(p["context"]["channel_id"], "ch-1");
    assert_eq!(p["context"]["channel_seq"], 7);
    let none = build_params("hi", "t-1", Some("t-0"), None, None, None);
    assert!(none["context"].get("channel_id").is_none());
    assert!(none["context"].get("channel_seq").is_none());
}

#[test]
fn build_params_attaches_image_as_data_part() {
    let p = build_params(
        "what is this?",
        "t-3",
        None,
        Some(("image/png", "QkFTRTY0")),
        None,
        None,
    );
    let parts = p["message"]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 2, "text part + image data part");
    assert_eq!(parts[0]["kind"], "text");
    assert_eq!(parts[1]["kind"], "data");
    assert_eq!(parts[1]["mimeType"], "image/png");
    assert_eq!(parts[1]["data"]["base64"], "QkFTRTY0");
    // A non-PNG paste threads its own mime.
    let jpg = build_params("x", "t-5", None, Some(("image/jpeg", "QQ==")), None, None);
    assert_eq!(jpg["message"]["parts"][1]["mimeType"], "image/jpeg");
    // No image → no data part (back-compat).
    let plain = build_params("hi", "t-4", None, None, None, None);
    assert_eq!(plain["message"]["parts"].as_array().unwrap().len(), 1);
}

#[test]
fn extract_reply_finds_last_agent_message() {
    let task = json!({
        "id": "task-9",
        "messages": [
            { "role": "user", "parts": [{ "kind": "text", "text": "q" }] },
            { "role": "agent", "parts": [
                { "kind": "text", "text": "Hello " },
                { "kind": "text", "text": "world" }
            ]}
        ]
    });
    let (reply, id) = extract_reply(&task);
    assert_eq!(reply, "Hello world");
    assert_eq!(id.as_deref(), Some("task-9"));
}

/// #2071: a failed turn threads only when the runtime says it stored it.
#[test]
fn remembered_task_id_requires_the_runtime_flag() {
    let failed = json!({
        "id": "task-7",
        "state": "failed",
        "error": { "message": "tool call denied: timed out" },
        "usage": { "input_tokens": 1, "remembered": true }
    });
    assert_eq!(remembered_task_id(&failed).as_deref(), Some("task-7"));
    // An older runtime: no flag, no threading.
    let old = json!({
        "id": "task-7",
        "state": "failed",
        "error": { "message": "tool call denied: timed out" },
        "usage": { "input_tokens": 1 }
    });
    assert_eq!(remembered_task_id(&old), None);
}

#[test]
fn task_outcome_failed_surfaces_error() {
    let task = json!({ "id": "t", "state": "failed", "error": { "message": "rate limited" }, "messages": [] });
    assert_eq!(task_outcome(&task).unwrap_err(), "rate limited");
}

#[test]
fn task_outcome_cancelled_without_error_message() {
    let task = json!({ "id": "t", "state": "cancelled", "messages": [] });
    assert_eq!(task_outcome(&task).unwrap_err(), "agent task cancelled");
}

#[test]
fn attached_proposal_reads_the_reply_data_part() {
    let task = json!({
        "id": "t",
        "state": "completed",
        "messages": [{ "role": "agent", "parts": [
            { "kind": "text", "text": "needs a restart" },
            { "kind": "data", "mimeType": mur_common::proposal::PROPOSAL_MIME,
              "data": { "label": "restart to apply", "kind": "restart" } }
        ]}]
    });
    let p = attached_proposal(&task).expect("chip");
    assert_eq!(p.kind, mur_common::proposal::ProposalKind::Restart);
    assert_eq!(task_outcome(&task).unwrap().0, "needs a restart");
}

#[test]
fn task_outcome_completed_returns_reply() {
    let task = json!({
        "id": "t9",
        "state": "completed",
        "messages": [{ "role": "agent", "parts": [{ "kind": "text", "text": "hi" }] }]
    });
    let (reply, id) = task_outcome(&task).unwrap();
    assert_eq!(reply, "hi");
    assert_eq!(id.as_deref(), Some("t9"));
}

#[test]
fn stream_msg_task_id_accessor() {
    let d = StreamMsg::Delta {
        task_id: "x".into(),
        text: "a".into(),
        thinking: false,
    };
    assert_eq!(d.task_id(), Some("x"));
    assert_eq!(StreamMsg::Note("n".into()).task_id(), None);
}

#[test]
fn hitl_request_parses_fields_with_fallback() {
    let h = HitlRequest::from_value(
        json!({
            "hitl_id": "h1",
            "tool_name": "bash",
            "tool_input": { "command": "ls" }
        }),
        std::time::Instant::now(),
    );
    assert_eq!(h.hitl_id, "h1");
    assert_eq!(h.tool_name, "bash");
    assert_eq!(h.tool_input["command"], "ls");
}

/// Line prompts sign the whole call, so they must print the whole call.
#[test]
fn a_line_prompt_prints_everything_the_answer_signs() {
    let command = format!("echo {}\nrm -rf ~/work\u{202e}", "x".repeat(500));
    let call = json!({
        "tool_name": "bash", "risk": "destructive", "prompt": "why",
        "tool_input": { "command": command, "cwd": "/srv/live" },
    });
    let (_, _, text) = tool_tier_and_call(&call);
    for part in [
        "x".repeat(500).as_str(),
        "rm -rf ~/work\\u{202e}",
        "/srv/live",
        "prompt: why",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains('\u{202e}'));
}
