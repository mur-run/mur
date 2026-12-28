//! The breakpoint that lets the next turn read this turn's history back.

use mur_common::model::CacheTtl;
use serde_json::{Value, json};

use super::AnthropicClient;
use crate::llm::{LlmRequest, RichMessage, ToolDef};

fn text(role: &str, content: &str) -> RichMessage {
    RichMessage::Text {
        role: role.into(),
        content: content.into(),
    }
}

fn context(dir: &str) -> RichMessage {
    RichMessage::TurnContext {
        content: format!("<turn_context>{dir}</turn_context>"),
    }
}

fn body(messages: Vec<RichMessage>) -> Value {
    let req = LlmRequest {
        messages,
        tools: vec![ToolDef {
            name: "bash".into(),
            description: "run".into(),
            input_schema: json!({"type": "object"}),
        }],
        ..Default::default()
    };
    AnthropicClient::new("http://x".into(), "k".into(), "m".into())
        .with_cache_ttl(CacheTtl::OneHour)
        .request_body(&req, false)
}

/// Every message block as `(role, block without marker, marked)`. Block
/// boundaries and roles are what the cache matches on.
fn blocks(body: &Value) -> Vec<(String, Value, bool)> {
    let mut out = vec![];
    for m in body["messages"].as_array().unwrap() {
        let content = match &m["content"] {
            Value::String(s) => vec![json!({"type": "text", "text": s})],
            other => other.as_array().unwrap().clone(),
        };
        for mut b in content {
            let marked = b.as_object_mut().unwrap().remove("cache_control").is_some();
            out.push((m["role"].as_str().unwrap().to_string(), b, marked));
        }
    }
    out
}

fn stripped(blocks: &[(String, Value, bool)]) -> Vec<(String, Value)> {
    blocks.iter().map(|b| (b.0.clone(), b.1.clone())).collect()
}

#[test]
fn the_history_entry_one_turn_writes_is_a_prefix_of_the_next_turn() {
    let head = || vec![text("system", "S"), text("user", "PINNED")];
    let history = [text("user", "u1"), text("agent", "a1")];
    let turn = |prior: &[RichMessage], dir: &str, msg: &str| {
        let mut m = head();
        m.extend_from_slice(prior);
        m.push(context(dir));
        m.push(text("user", msg));
        body(m)
    };
    let second = turn(&history, "turn-b", "u2");
    let longer = [
        history.to_vec(),
        vec![text("user", "u2"), text("agent", "a2")],
    ]
    .concat();
    let third = turn(&longer, "turn-c", "u3");

    assert_eq!(second["system"], third["system"]);
    assert_eq!(second["tools"], third["tools"]);
    let (second, third) = (blocks(&second), blocks(&third));
    let end = second.iter().position(|b| b.2).expect("history marker") + 1;
    assert_eq!(second[end - 1].1["text"], "a1");
    assert_eq!(stripped(&second[..end]), stripped(&third[..end]));
    // Two in the messages, plus tools and system: the API's limit of four.
    assert_eq!(second.iter().filter(|b| b.2).count(), 2);
    assert!(second.last().unwrap().2, "trailing marker stays");
}

#[test]
fn a_first_turn_marks_the_pinned_block_even_when_merged_with_the_context() {
    let b = body(vec![
        text("user", "PINNED"),
        context("turn-a"),
        text("user", "u1"),
    ]);
    assert_eq!(b["messages"].as_array().unwrap().len(), 1, "roles merge");
    let marks: Vec<bool> = blocks(&b).iter().map(|b| b.2).collect();
    assert_eq!(marks, [true, false, true]);
}

#[test]
fn with_nothing_before_the_context_only_the_last_block_is_marked() {
    let b = body(vec![
        text("system", "S"),
        context("turn-a"),
        text("user", "u1"),
    ]);
    let marks: Vec<bool> = blocks(&b).iter().map(|b| b.2).collect();
    assert_eq!(marks, [false, true]);
}
