//! A model that declines (`stop_reason=refusal`) has answered. The turn must
//! not ask the same question again, nor tell the user to "continue".

use super::*;
use mur_common::channel::{MODEL_REFUSED_REMEDY, is_model_refusal};
use mur_common::hitl::Autonomy;

/// Optionally shows text and calls a tool first, then refuses every call.
struct RefusingLlm {
    calls: std::sync::atomic::AtomicUsize,
    first_text: Option<&'static str>,
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for RefusingLlm {
    async fn generate(
        &self,
        _req: crate::llm::LlmRequest,
    ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
        let call = self.calls.fetch_add(1, Ordering::Relaxed);
        match self.first_text {
            Some(text) if call == 0 => Ok(crate::llm::LlmResponse {
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
                text: text.into(),
                input_tokens: 5,
                output_tokens: 5,
                model: "test".into(),
                tool_calls: vec![crate::llm::ToolCallResult {
                    call_id: "r1".into(),
                    tool_name: "read_file".into(),
                    input: serde_json::json!({"path": "x"}),
                }],
                stop_reason: crate::llm::StopReason::ToolUse,
                registry_key: None,
            }),
            _ => Err(crate::llm::LlmError::SafetyPolicyRejected(
                "declined".into(),
            )),
        }
    }
    fn model_name(&self) -> &str {
        "refusing"
    }
}

fn refusing(first_text: Option<&'static str>) -> (Arc<RefusingLlm>, TaskRunner) {
    let llm = Arc::new(RefusingLlm {
        calls: std::sync::atomic::AtomicUsize::new(0),
        first_text,
    });
    let runner = TaskRunner::with_llm(llm.clone())
        .with_pending_approvals(empty_pending_approvals())
        .with_notifier(tokio::sync::mpsc::channel(16).0)
        .with_hitl_timeout_secs(1)
        .with_iteration_ceiling(50);
    (llm, runner)
}

#[tokio::test]
async fn a_refusal_fails_the_turn_without_a_retry() {
    let (llm, runner) = refusing(None);
    let outcome = Arc::new(runner).run_sync(loop_spec("refused")).await;
    let TaskOutcome::Failed(task) = outcome else {
        panic!("a refused turn must fail, got {outcome:?}");
    };
    let message = task.error.expect("error").message;
    assert!(is_model_refusal(&message), "{message}");
    assert_eq!(llm.calls.load(Ordering::Relaxed), 1, "asked only once");
}

#[tokio::test]
async fn a_refusal_after_shown_text_does_not_advise_continuing() {
    let (llm, runner) = refusing(Some("looking first"));
    let (sink, _seen) = tokio::sync::mpsc::channel(64);
    let outcome = runner
        .run_sync_streaming(user_turn("go", "t-refused", None), sink, None)
        .await;
    let TaskOutcome::Completed(task) = outcome else {
        panic!("shown text must settle the turn, got {outcome:?}");
    };
    let ledger = ledger_of(task.messages.last().expect("reply")).expect("ledger part");
    let remedy = ledger.stop.remedy("a1").expect("remedy");
    assert!(remedy.contains(MODEL_REFUSED_REMEDY), "{remedy}");
    assert!(!remedy.contains("ask it to continue"), "{remedy}");
    assert_eq!(llm.calls.load(Ordering::Relaxed), 2, "no retry");
}

// ── A reply that starts, then refuses (#3160) ───────────────────────────────
// These drive the real Anthropic client, so they cover what the wire says all
// the way to how the turn settles.

const PARTIAL: &str = "Here is the first half";
const TEXT_BLOCK: &str = concat!(
    r#"data: {"type":"content_block_start","content_block":{"type":"text"}}"#,
    "\n\n",
    r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"Here is the first half"}}"#,
    "\n\n",
    r#"data: {"type":"content_block_stop"}"#,
    "\n\n",
);
const TOOL_BLOCK: &str = concat!(
    r#"data: {"type":"content_block_start","content_block":{"type":"tool_use","id":"t1","name":"bash"}}"#,
    "\n\n",
    r#"data: {"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}}"#,
    "\n\n",
    r#"data: {"type":"content_block_stop"}"#,
    "\n\n",
);

/// One streamed reply: `blocks`, then `stop_reason`.
fn sse(blocks: &[&str], stop_reason: &str) -> String {
    format!(
        "data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":900}}}}}}\n\n\
         {}data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{stop_reason}\"}},\
         \"usage\":{{\"output_tokens\":18}}}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n",
        blocks.concat()
    )
}

struct Ran {
    outcome: TaskOutcome,
    /// Everything sent to the live stream; all that `--plain` prints.
    streamed: String,
    model_calls: usize,
    tool_runs: u64,
}

/// Run one turn against a server that gives `reply` to every request.
async fn run_against(reply: String, streaming: bool, tools: bool, autonomy: Autonomy) -> Ran {
    let _serial = crate::llm::MOCK_SERVER_LOCK.lock().await;
    let server = httpmock::MockServer::start_async().await;
    let mock = server
        .mock_async(|when, then| {
            when.method(httpmock::Method::POST).path("/v1/messages");
            then.status(200)
                .header("content-type", "text/event-stream")
                .body(reply);
        })
        .await;
    let runs = Arc::new(AtomicU64::new(0));
    let client = crate::llm::anthropic::AnthropicClient::new(
        server.base_url(),
        "test-key".into(),
        "claude-opus-5".into(),
    );
    let mut runner = TaskRunner::with_llm(Arc::new(client));
    if tools {
        runner = runner
            .with_tools(vec![Arc::new(CountingBashTool {
                calls: runs.clone(),
                ..Default::default()
            })])
            .with_tools_policy(vec![mur_common::agent::ToolRule {
                pattern: "bash".into(),
                policy: mur_common::agent::ToolPolicy::Allow,
                risk: None,
                bypass_builtin_tier_floor: Default::default(),
            }])
            .with_pending_approvals(empty_pending_approvals())
            .with_notifier(tokio::sync::mpsc::channel(16).0)
            .with_hitl_timeout_secs(1)
            .with_autonomy(autonomy)
            .with_iteration_ceiling(4);
    }
    let mut streamed = String::new();
    let outcome = if streaming {
        let (sink, mut seen) = tokio::sync::mpsc::channel(64);
        let outcome = runner
            .run_sync_streaming(user_turn("go", "t-partial", None), sink, None)
            .await;
        while let Ok(delta) = seen.try_recv() {
            streamed.push_str(&delta.text);
        }
        outcome
    } else {
        Arc::new(runner).run_sync(loop_spec("go")).await
    };
    Ran {
        outcome,
        streamed,
        model_calls: mock.hits_async().await,
        tool_runs: runs.load(Ordering::Relaxed),
    }
}

/// The turn kept the shown text, marked it cut short, and says it was refused.
/// The live stream says so too: a client that prints only the stream would
/// otherwise show half an answer as a whole one.
fn assert_settled_as_refused(ran: Ran) {
    let streamed = &ran.streamed;
    assert!(streamed.starts_with(PARTIAL), "{streamed}");
    for expected in [
        crate::llm::LLM_FAILED_TRUNCATION_MARKER,
        MODEL_REFUSED_REMEDY,
    ] {
        assert_eq!(streamed.matches(expected).count(), 1, "{streamed}");
    }
    let TaskOutcome::Completed(task) = ran.outcome else {
        panic!("shown text must settle the turn, got {:?}", ran.outcome);
    };
    let reply = task.messages.last().expect("reply");
    let text = text_of(reply);
    assert!(text.contains(PARTIAL), "{text}");
    assert!(
        text.contains(crate::llm::LLM_FAILED_TRUNCATION_MARKER),
        "{text}"
    );
    let ledger = ledger_of(reply).expect("ledger part");
    assert!(!ledger.stop.is_clean(), "{:?}", ledger.stop);
    let remedy = ledger.stop.remedy("a1").expect("remedy");
    assert!(remedy.contains(MODEL_REFUSED_REMEDY), "{remedy}");
    let usage = task.usage.expect("usage");
    assert_eq!(usage["truncated"], true, "{usage}");
    assert_eq!(usage["output_tokens"], 18, "a refusal is billed: {usage}");
}

fn assert_failed_as_refused(outcome: TaskOutcome) {
    let TaskOutcome::Failed(task) = outcome else {
        panic!("nothing was shown, so the turn must fail: {outcome:?}");
    };
    let message = task.error.expect("error").message;
    assert!(is_model_refusal(&message), "{message}");
}

#[tokio::test]
async fn streamed_text_then_a_refusal_settles_as_refused() {
    let ran = run_against(sse(&[TEXT_BLOCK], "refusal"), true, true, Autonomy::Ask).await;
    assert_eq!(ran.model_calls, 1);
    assert_settled_as_refused(ran);
}

/// Without tools the turn takes the single-call path, not the loop.
#[tokio::test]
async fn streamed_text_then_a_refusal_settles_as_refused_without_tools() {
    let ran = run_against(sse(&[TEXT_BLOCK], "refusal"), true, false, Autonomy::Ask).await;
    assert_eq!(ran.model_calls, 1);
    assert_settled_as_refused(ran);
}

#[tokio::test]
async fn unshown_text_then_a_refusal_fails_the_turn() {
    for tools in [true, false] {
        let ran = run_against(sse(&[TEXT_BLOCK], "refusal"), false, tools, Autonomy::Ask).await;
        assert_eq!(ran.model_calls, 1);
        assert_failed_as_refused(ran.outcome);
    }
}

#[tokio::test]
async fn a_tool_call_in_a_refused_reply_does_not_run() {
    for streaming in [true, false] {
        let reply = sse(&[TOOL_BLOCK], "refusal");
        let ran = run_against(reply, streaming, true, Autonomy::Ask).await;
        assert_eq!(ran.tool_runs, 0);
        assert_eq!(ran.model_calls, 1);
        assert_failed_as_refused(ran.outcome);
    }
    let reply = sse(&[TEXT_BLOCK, TOOL_BLOCK], "refusal");
    let ran = run_against(reply, true, true, Autonomy::Ask).await;
    assert_eq!(ran.tool_runs, 0);
    assert_settled_as_refused(ran);
}

/// `autonomy: continue` nudges a model that ended its turn. A refusal is not
/// that, so the refused request must not be sent again.
#[tokio::test]
async fn continue_autonomy_does_not_nudge_a_refusal() {
    let reply = sse(&[TEXT_BLOCK], "refusal");
    let ran = run_against(reply, true, true, Autonomy::Continue).await;
    assert_eq!(ran.model_calls, 1);
    assert_settled_as_refused(ran);
}

/// Controls: the same replies with a normal stop reason.
#[tokio::test]
async fn the_same_replies_with_a_normal_stop_are_unchanged() {
    let ran = run_against(sse(&[TEXT_BLOCK], "end_turn"), true, true, Autonomy::Ask).await;
    let TaskOutcome::Completed(task) = ran.outcome else {
        panic!("expected Completed, got {:?}", ran.outcome);
    };
    let reply = task.messages.last().expect("reply");
    assert!(ledger_of(reply).expect("ledger").stop.is_clean());
    assert!(!text_of(reply).contains("output truncated"));
    assert_eq!(ran.streamed, PARTIAL);

    let ran = run_against(sse(&[TOOL_BLOCK], "tool_use"), true, true, Autonomy::Ask).await;
    assert!(ran.tool_runs > 0, "a normal tool call runs");
}
