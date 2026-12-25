//! A model that declines (`stop_reason=refusal`) has answered. The turn must
//! not ask the same question again, nor tell the user to "continue".

use super::*;
use mur_common::channel::{MODEL_REFUSED_REMEDY, is_model_refusal};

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
