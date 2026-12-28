//! `RichMessage` → Anthropic `/v1/messages` wire shape.

use mur_common::model::CacheTtl;
use serde_json::json;

use crate::llm::RichMessage;

pub(super) use crate::llm::BLANK_USER_TURN;

/// Convert `RichMessage` list to Anthropic wire format.
/// Returns `(system_text, conversation_messages, agent_text_for_stream)`.
/// Agent_text is the last assistant text for streaming (unused in non-streaming).
pub(super) fn rich_messages_to_anthropic(
    msgs: &[RichMessage],
) -> (Option<String>, Vec<serde_json::Value>, Option<String>) {
    /// Push a `{role, content}` entry, merging into the last entry when roles
    /// match (Anthropic 400s on consecutive same-role messages).
    fn push_coalesced(convo: &mut Vec<serde_json::Value>, role: &str, content: serde_json::Value) {
        /// Normalize message content to an array of content blocks.
        fn blocks(content: serde_json::Value) -> Vec<serde_json::Value> {
            match content {
                serde_json::Value::Array(a) => a,
                serde_json::Value::String(s) => vec![json!({"type": "text", "text": s})],
                other => vec![other],
            }
        }
        if let Some(last) = convo.last_mut()
            && last["role"] == role
        {
            let mut merged = blocks(last["content"].take());
            merged.extend(blocks(content));
            last["content"] = json!(merged);
            return;
        }
        convo.push(json!({"role": role, "content": content}));
    }

    let mut system_chunks: Vec<String> = Vec::new();
    let mut convo: Vec<serde_json::Value> = Vec::new();

    for m in msgs {
        match m {
            RichMessage::Text { role, content } => {
                if role == "system" {
                    system_chunks.push(content.clone());
                } else if content.trim().is_empty() {
                    // An image-only paste is remembered as an empty user text
                    // (the image itself is not stored). Anthropic 400s on an
                    // empty text block, which wedges every later turn of the
                    // channel. A blank user turn keeps its slot with a marker
                    // (history must still open on `user`); a blank assistant
                    // turn carries nothing and is dropped.
                    if role != "agent" && role != "assistant" {
                        push_coalesced(&mut convo, role.as_str(), json!(BLANK_USER_TURN));
                    }
                    continue;
                } else {
                    let r = if role == "agent" {
                        "assistant"
                    } else {
                        role.as_str()
                    };
                    push_coalesced(&mut convo, r, json!(content));
                }
            }
            RichMessage::ToolUse { text, calls } => {
                let mut parts: Vec<serde_json::Value> = Vec::new();
                if let Some(t) = text
                    && !t.trim().is_empty()
                {
                    parts.push(json!({"type": "text", "text": t}));
                }
                for c in calls {
                    parts.push(json!({
                        "type": "tool_use",
                        "id": c.call_id,
                        "name": c.tool_name,
                        "input": c.input,
                    }));
                }
                push_coalesced(&mut convo, "assistant", json!(parts));
            }
            RichMessage::ToolResults { results } => {
                let parts: Vec<serde_json::Value> = results
                    .iter()
                    .map(|r| {
                        // `content` stays a bare string when there is no image,
                        // so the overwhelmingly common shape is byte-identical
                        // to what this adapter always sent — a tool result that
                        // gained an empty `images` vec must not change the
                        // request (and must not break the prompt cache).
                        let content = if r.images.is_empty() {
                            json!(r.content)
                        } else {
                            let mut blocks = vec![json!({
                                "type": "text",
                                "text": r.content,
                            })];
                            blocks.extend(r.images.iter().map(|img| {
                                json!({
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": img.media_type,
                                        "data": img.data,
                                    },
                                })
                            }));
                            json!(blocks)
                        };
                        json!({
                            "type": "tool_result",
                            "tool_use_id": r.call_id,
                            "content": content,
                            "is_error": r.is_error,
                        })
                    })
                    .collect();
                push_coalesced(&mut convo, "user", json!(parts));
            }
            RichMessage::ImageText {
                role,
                media_type,
                data,
                text,
            } => {
                let r = if role == "agent" {
                    "assistant"
                } else {
                    role.as_str()
                };
                // Image block first (Anthropic's recommended ordering), then
                // the caption — skipped when empty so an image-only paste works.
                let mut parts = vec![json!({
                    "type": "image",
                    "source": {"type": "base64", "media_type": media_type, "data": data},
                })];
                if !text.trim().is_empty() {
                    parts.push(json!({"type": "text", "text": text}));
                }
                push_coalesced(&mut convo, r, json!(parts));
            }
            RichMessage::TurnLedger { turn, memory } => {
                push_coalesced(
                    &mut convo,
                    "user",
                    json!(crate::turn_ledger::render_memory(*turn, memory)),
                );
            }
            RichMessage::TurnContext { content } => {
                push_coalesced(&mut convo, "user", json!(content));
            }
        }
    }

    let system = if system_chunks.is_empty() {
        None
    } else {
        Some(system_chunks.join("\n\n"))
    };
    (system, convo, None)
}

/// The `cache_control` value of every breakpoint in a request. One helper, so
/// the breakpoints cannot disagree: the API rejects a longer TTL after a
/// shorter one. 5m is the API's default and is left unsaid, which keeps the
/// body of an entry without `cache_ttl` unchanged.
pub(super) fn cache_marker(ttl: CacheTtl) -> serde_json::Value {
    match ttl {
        CacheTtl::FiveMinutes => json!({"type": "ephemeral"}),
        CacheTtl::OneHour => json!({"type": "ephemeral", "ttl": "1h"}),
    }
}

/// Put a prompt-cache breakpoint on the last content block of the last
/// message. The API walks back from a breakpoint to the longest cached
/// prefix, so one trailing marker per request is enough for every earlier
/// call of the same turn to come back as a cache read; a string body becomes
/// a one-block array because `cache_control` lives on blocks, not messages.
pub(super) fn mark_cache_breakpoint(convo: &mut [serde_json::Value], ttl: CacheTtl) {
    let Some(last) = convo.last_mut() else { return };
    let blocks = content_blocks(last).len();
    mark_block(last, blocks.wrapping_sub(1), ttl);
}

/// Put a second breakpoint on the last block before this turn's
/// [`RichMessage::TurnContext`]. The trailing breakpoint cannot serve the next
/// turn: the entry it writes covers this turn's context and tool calls, which
/// are not replayed. This one closes an entry over the replayed history alone.
/// `convo` must be the conversion of `msgs`.
pub(super) fn mark_history_breakpoint(
    msgs: &[RichMessage],
    convo: &mut [serde_json::Value],
    ttl: CacheTtl,
) {
    let Some(at) = msgs
        .iter()
        .rposition(|m| matches!(m, RichMessage::TurnContext { .. }))
    else {
        return;
    };
    // Conversion only ever appends, so the prefix's last block sits at the
    // same place in the full list, even when later text was merged after it.
    let (_, mut prefix, _) = rich_messages_to_anthropic(&msgs[..at]);
    let Some(last) = prefix.last_mut() else {
        return;
    };
    let block = content_blocks(last).len().wrapping_sub(1);
    let message = prefix.len() - 1;
    mark_block(&mut convo[message], block, ttl);
}

/// `message`'s content as blocks, lifting a bare string to a one-block array.
fn content_blocks(message: &mut serde_json::Value) -> &mut [serde_json::Value] {
    let content = &mut message["content"];
    if let Some(s) = content.as_str().map(str::to_owned) {
        *content = json!([{"type": "text", "text": s}]);
    }
    content.as_array_mut().map_or(&mut [], |a| a.as_mut_slice())
}

fn mark_block(message: &mut serde_json::Value, block: usize, ttl: CacheTtl) {
    if let Some(b) = content_blocks(message).get_mut(block) {
        b["cache_control"] = cache_marker(ttl);
    }
}
