//! A reply whose only content is `stop_reason=refusal` is the model's answer,
//! not a malformed or empty response.

use super::response::{StreamAccum, apply_sse_event, finish_stream, parse_response_body};
use crate::llm::LlmError;
use serde_json::json;

/// It must not carry the "empty streamed response" text that task_runner
/// retries on.
#[test]
fn a_refused_stream_is_a_safety_rejection_not_an_empty_stream() {
    let mut acc = StreamAccum::default();
    for event in [
        json!({"type":"message_start","message":{"usage":{"input_tokens":900,"output_tokens":0}}}),
        json!({"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":0}}),
        json!({"type":"message_stop"}),
    ] {
        apply_sse_event(&mut acc, &event);
    }
    let err = finish_stream(acc, "claude-x".into(), false).unwrap_err();
    assert!(matches!(err, LlmError::SafetyPolicyRejected(_)), "{err:?}");
    let text = err.to_string();
    assert!(mur_common::channel::is_model_refusal(&text), "{text}");
    assert!(!text.contains("empty streamed response"), "{text}");
}

/// The non-streaming path used to return a refusal as a blank, clean reply.
#[test]
fn a_refused_body_is_a_safety_rejection_not_a_blank_reply() {
    let err = parse_response_body(&json!({"content": [], "stop_reason": "refusal"})).unwrap_err();
    assert!(matches!(err, LlmError::SafetyPolicyRejected(_)), "{err:?}");
}
