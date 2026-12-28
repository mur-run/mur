//! `cache_ttl` in the request body: the marker each breakpoint carries.

use super::*;
use crate::llm::{RichMessage, ToolDef};

fn client() -> AnthropicClient {
    AnthropicClient::new("http://x".into(), "k".into(), "claude-opus-5-6".into())
}

fn request() -> LlmRequest {
    let text = |role: &str, content: &str| RichMessage::Text {
        role: role.into(),
        content: content.into(),
    };
    let tool = |name: &str| ToolDef {
        name: name.into(),
        description: format!("{name} tool"),
        input_schema: json!({"type": "object"}),
    };
    LlmRequest {
        messages: vec![text("system", "be brief"), text("user", "hi")],
        tools: vec![tool("read_file"), tool("bash")],
        ..Default::default()
    }
}

/// The whole body with `marker` on the three breakpoints and nowhere else.
fn body_with(marker: serde_json::Value) -> serde_json::Value {
    json!({
        "model": "claude-opus-5-6",
        "max_tokens": DEFAULT_MAX_TOKENS,
        "system": [{"type": "text", "text": "be brief", "cache_control": marker.clone()}],
        "messages": [{
            "role": "user",
            "content": [{"type": "text", "text": "hi", "cache_control": marker.clone()}],
        }],
        "tools": [
            {
                "name": "read_file",
                "description": "read_file tool",
                "input_schema": {"type": "object"},
            },
            {
                "name": "bash",
                "description": "bash tool",
                "input_schema": {"type": "object"},
                "cache_control": marker,
            },
        ],
    })
}

/// Entries that do not opt in must not change by a byte: a changed prefix
/// would rewrite every live cache on upgrade.
#[test]
fn five_minutes_sends_the_marker_without_a_ttl() {
    let today = body_with(json!({"type": "ephemeral"}));
    assert_eq!(client().request_body(&request(), false), today);
    let explicit = client().with_cache_ttl(CacheTtl::FiveMinutes);
    assert_eq!(explicit.request_body(&request(), false), today);
}

/// The API wants longer TTLs before shorter ones, so all three must agree.
#[test]
fn one_hour_is_on_exactly_the_three_breakpoints() {
    let hour = client().with_cache_ttl(CacheTtl::OneHour);
    assert_eq!(
        hour.request_body(&request(), false),
        body_with(json!({"type": "ephemeral", "ttl": "1h"}))
    );
}
