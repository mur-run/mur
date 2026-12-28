//! A reply that stops with `stop_reason=refusal` is the model declining, not a
//! malformed, empty or finished response.

use super::response::{StreamAccum, apply_sse_event, finish_stream, parse_response_body};
use crate::llm::{LlmError, StopReason};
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

/// The error text of a refusal carrying `details`, from both parsers. They
/// must agree, so every case below covers the two paths at once.
fn refusal_text(details: Option<serde_json::Value>) -> String {
    let mut delta = json!({"stop_reason": "refusal", "stop_sequence": null});
    let mut body = json!({"content": [], "stop_reason": "refusal"});
    if let Some(details) = details {
        delta["stop_details"] = details.clone();
        body["stop_details"] = details;
    }
    let mut acc = StreamAccum::default();
    for event in [
        json!({"type": "message_delta", "delta": delta, "usage": {"output_tokens": 18}}),
        json!({"type": "message_stop"}),
    ] {
        apply_sse_event(&mut acc, &event);
    }
    let streamed = finish_stream(acc, "claude-x".into(), false).unwrap_err();
    let whole = parse_response_body(&body).unwrap_err();
    for err in [&streamed, &whole] {
        assert!(matches!(err, LlmError::SafetyPolicyRejected(_)), "{err:?}");
    }
    let text = streamed.to_string();
    assert_eq!(text, whole.to_string());
    assert!(mur_common::channel::is_model_refusal(&text), "{text}");
    text
}

#[test]
fn a_refusal_names_its_category_and_explanation() {
    let text = refusal_text(Some(json!({
        "type": "refusal",
        "category": "cyber",
        "explanation": "It could enable cyber harm.",
    })));
    assert!(text.contains("category=cyber"), "{text}");
    assert!(text.ends_with("It could enable cyber harm."), "{text}");
    let advice = mur_common::channel::failure_with_advice(&text);
    assert!(advice.contains("switch models"), "{advice}");
}

/// The provider's advice for this one is to change the prompt; another model
/// is not recommended.
#[test]
fn a_reasoning_extraction_refusal_is_not_told_to_switch_models() {
    let text = refusal_text(Some(json!({
        "type": "refusal", "category": "reasoning_extraction", "explanation": null,
    })));
    assert!(text.contains("category=reasoning_extraction"), "{text}");
    let advice = mur_common::channel::failure_with_advice(&text);
    assert!(advice.contains("system prompt"), "{advice}");
    assert!(!advice.contains("switch models"), "{advice}");
}

#[test]
fn a_refusal_without_details_reads_as_it_did() {
    let bare = "safety policy rejected: the model declined to answer (stop_reason=refusal)";
    let nulls = json!({"type": "refusal", "category": null, "explanation": null});
    for details in [None, Some(json!(null)), Some(nulls)] {
        assert_eq!(refusal_text(details.clone()), bare, "{details:?}");
    }
}

#[test]
fn an_unknown_category_is_shown_as_sent() {
    let text = refusal_text(Some(json!({"type": "refusal", "category": "brand_new_v2"})));
    assert!(text.contains("category=brand_new_v2"), "{text}");
    let advice = mur_common::channel::failure_with_advice(&text);
    assert!(advice.contains("switch models"), "{advice}");
}

/// A stream of `text` (if any) and one tool call, ended by a refusal.
fn refused_after(text: &str, interrupted: bool) -> Result<crate::llm::LlmResponse, LlmError> {
    let mut acc = StreamAccum::default();
    for event in [
        json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_start",
               "content_block": {"type": "tool_use", "id": "t1", "name": "bash"}}),
        json!({"type": "content_block_stop"}),
        json!({"type": "message_delta", "delta": {"stop_reason": "refusal"},
               "usage": {"output_tokens": 18}}),
    ] {
        apply_sse_event(&mut acc, &event);
    }
    finish_stream(acc, "claude-x".into(), interrupted)
}

/// Even when the stream then goes quiet: the model had already declined.
#[test]
fn a_stream_refused_after_text_keeps_the_text_and_drops_the_tool_calls() {
    for interrupted in [false, true] {
        let reply = refused_after("half", interrupted).unwrap();
        assert_eq!(reply.text, "half");
        assert_eq!(reply.output_tokens, 18);
        assert!(reply.tool_calls.is_empty(), "{:?}", reply.tool_calls);
        let StopReason::Refused(reason) = reply.stop_reason else {
            panic!("expected a refusal, got {:?}", reply.stop_reason);
        };
        let text = LlmError::SafetyPolicyRejected(reason).to_string();
        assert!(mur_common::channel::is_model_refusal(&text), "{text}");
    }
}

#[test]
fn a_stream_refused_after_only_a_tool_call_is_an_error() {
    let err = refused_after("", false).unwrap_err();
    assert!(matches!(err, LlmError::SafetyPolicyRejected(_)), "{err:?}");
}

#[test]
fn a_body_refused_after_output_is_an_error() {
    let text = json!({"type": "text", "text": "half"});
    let tool = json!({"type": "tool_use", "id": "t1", "name": "bash", "input": {}});
    for content in [json!([text]), json!([tool]), json!([text, tool])] {
        let err = parse_response_body(&json!({"content": content, "stop_reason": "refusal"}))
            .unwrap_err();
        assert!(matches!(err, LlmError::SafetyPolicyRejected(_)), "{err:?}");
    }
}
