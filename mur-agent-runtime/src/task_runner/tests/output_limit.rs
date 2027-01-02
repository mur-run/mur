use super::*;
use crate::llm::stub::SequenceLlm;
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse, RichMessage, StopReason};
use crate::task_runner::output_limit::CUT_OFF_LIMIT;

/// Plays a script, knows its ceiling, and keeps the requests it was sent.
struct Capped {
    script: SequenceLlm,
    seen: std::sync::Mutex<Vec<LlmRequest>>,
}

#[async_trait::async_trait]
impl LlmClient for Capped {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        self.seen.lock().unwrap().push(req.clone());
        self.script.generate(req).await
    }
    fn model_name(&self) -> &str {
        "capped"
    }
    fn output_ceiling(&self) -> Option<u32> {
        Some(12_345)
    }
}

fn text(m: &RichMessage) -> &str {
    match m {
        RichMessage::Text { content, .. } => content,
        _ => "",
    }
}

/// Run one turn; return the task and every request the model received.
async fn run(
    responses: Vec<LlmResponse>,
    attended: bool,
) -> (mur_common::a2a::Task, Vec<LlmRequest>) {
    let llm = Arc::new(Capped {
        script: SequenceLlm::new(responses),
        seen: Default::default(),
    });
    let runner = Arc::new(
        TaskRunner::with_llm(llm.clone())
            .with_pending_approvals(empty_pending_approvals())
            .with_notifier(tokio::sync::mpsc::channel(16).0)
            .with_iteration_ceiling(50),
    );
    let spec = TaskSpec {
        attended,
        ..loop_spec("go")
    };
    let outcome = runner.run_sync(spec).await;
    let TaskOutcome::Completed(task) = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    let seen = llm.seen.lock().unwrap().clone();
    (task, seen)
}

fn reply(task: &mur_common::a2a::Task) -> String {
    task.messages.last().map(text_of).unwrap_or_default()
}

#[tokio::test]
async fn the_guidance_names_what_was_cut_off_and_the_limit() {
    let script = vec![
        truncated_tool_call_response("t"),
        truncated_thinking_only_response(),
        end_turn_response("done"),
    ];
    let (_, seen) = run(script, true).await;
    let last = |i: usize| text(seen[i].messages.last().unwrap()).to_string();
    assert!(last(1).contains("middle of a tool call"), "{}", last(1));
    assert!(last(2).contains("on thinking"), "{}", last(2));
    for i in [1, 2] {
        assert!(last(i).contains("at most 12345 tokens"), "{}", last(i));
    }
}

#[tokio::test]
async fn the_system_prompt_states_the_limit() {
    let (_, seen) = run(vec![end_turn_response("done")], true).await;
    let system = text(&seen[0].messages[0]);
    assert!(system.contains("at most 12345 tokens"), "{system}");
}

#[tokio::test]
async fn repeated_cut_offs_stop_the_turn() {
    let cut = CUT_OFF_LIMIT as usize;
    let mut script = vec![truncated_thinking_only_response(); cut];
    script.push(end_turn_response("SUMMARY"));
    let (task, seen) = run(script, true).await;
    assert_eq!(seen.len(), cut + 1, "the limit, then one summary call");
    assert!(reply(&task).contains("SUMMARY"));
    let usage = task.usage.unwrap();
    assert_eq!(usage["stop_reason"], "output_limit", "{usage}");
}

/// The summary itself can be cut off with nothing in it.
#[tokio::test]
async fn an_empty_summary_still_leaves_a_reply() {
    let (task, _) = run(vec![truncated_thinking_only_response()], true).await;
    let shown = reply(&task);
    assert!(shown.contains("Stopped: output_limit."), "{shown}");
}

/// Only an unbroken run of cut-offs counts.
#[tokio::test]
async fn a_usable_response_resets_the_count() {
    let mut tool_use = truncated_tool_call_response("ok");
    tool_use.stop_reason = crate::llm::StopReason::ToolUse;
    let cut = truncated_thinking_only_response;
    let done = end_turn_response("done");
    let (task, _) = run(vec![cut(), cut(), tool_use, cut(), cut(), done], true).await;
    assert!(reply(&task).contains("done"));
    assert!(task.usage.unwrap().get("stop_reason").is_none());
}

#[tokio::test]
async fn only_an_attended_reply_carries_the_notice() {
    for attended in [true, false] {
        let script = vec![
            truncated_tool_call_response("a"),
            truncated_tool_call_response("b"),
            end_turn_response("done"),
        ];
        let (task, _) = run(script, attended).await;
        let shown = reply(&task);
        let notices = shown.matches("cut off at the model's output limit").count();
        assert_eq!(notices, usize::from(attended), "{shown}");
    }
}

fn full(resp: LlmResponse) -> LlmResponse {
    LlmResponse {
        stop_reason: StopReason::ContextFull,
        ..resp
    }
}

/// A full context window is handled like a cut-off, but never called one: the
/// model, the user and the ledger are told about the window.
#[tokio::test]
async fn a_full_context_window_is_reported_as_itself() {
    let script = vec![
        full(truncated_tool_call_response("t")),
        full(truncated_thinking_only_response()),
        full(truncated_text_response("half")),
    ];
    let (task, seen) = run(script, true).await;
    let last = |i: usize| text(seen[i].messages.last().unwrap()).to_string();
    assert!(last(1).contains("middle of your tool call"), "{}", last(1));
    assert!(last(2).contains("while you were thinking"), "{}", last(2));
    for i in [1, 2] {
        assert!(last(i).contains("context window"), "{}", last(i));
        assert!(!last(i).contains("output limit"), "{}", last(i));
        assert!(!last(i).contains("12345"), "{}", last(i));
    }
    let marked = format!("half{}", crate::llm::CONTEXT_FULL_TRUNCATION_MARKER);
    let shown = reply(&task);
    assert!(shown.contains(&marked), "{shown}");
    assert!(shown.contains("stopped at context window full"), "{shown}");
    assert!(shown.contains("because the context window"), "{shown}");
    assert!(!shown.contains("max_tokens"), "{shown}");
    assert!(!shown.contains("output limit"), "{shown}");
    assert_eq!(task.usage.unwrap()["truncated"], true);

    // The path without tools handles replies on its own.
    let plain = SequenceLlm::new(vec![full(truncated_text_response("half"))]);
    let runner = TaskRunner::with_llm(Arc::new(plain));
    let outcome = runner.run_sync(loop_spec("go")).await;
    let TaskOutcome::Completed(task) = outcome else {
        panic!("expected Completed, got {outcome:?}");
    };
    assert!(reply(&task).contains(&marked), "{}", reply(&task));
}

#[tokio::test]
async fn a_window_that_stays_full_stops_the_turn_with_that_reason() {
    let cut = CUT_OFF_LIMIT as usize;
    let mut script = vec![full(truncated_thinking_only_response()); cut];
    script.push(end_turn_response("SUMMARY"));
    let (task, seen) = run(script, true).await;
    let asked = text(seen[cut].messages.last().unwrap());
    assert!(asked.contains("context window is full"), "{asked}");
    let shown = reply(&task);
    assert!(shown.contains("stopped at context window full"), "{shown}");
    assert_eq!(task.usage.unwrap()["stop_reason"], "context_full");
}
