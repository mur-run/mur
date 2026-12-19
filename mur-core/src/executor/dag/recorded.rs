//! What a step's `ToolResult` records of its output, and what the resume
//! cursor hands on from it to dependents (#2954).

use super::*;

/// The output a recorded `ToolResult` carries, and whether it is only an
/// excerpt. Rows written before the `truncated` flag existed are judged by
/// shape: a full-length excerpt ending in the truncation mark.
pub(super) fn recorded_output(payload: &serde_json::Value) -> (String, bool) {
    let text = payload
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let truncated = match payload.get("truncated").and_then(|v| v.as_bool()) {
        Some(flag) => flag,
        None => text.ends_with('…') && text.chars().count() > CHANNEL_EXCERPT_MAX_CHARS,
    };
    (text, truncated)
}

/// The excerpt of `text` a `ToolResult` records, and whether it is cut short.
pub(super) fn output_excerpt(text: &str) -> (String, bool) {
    (
        truncate_chars(text, CHANNEL_EXCERPT_MAX_CHARS),
        text.chars().nth(CHANNEL_EXCERPT_MAX_CHARS).is_some(),
    )
}

/// Why a recorded output handed to dependents may not be what they need. A
/// row with no `output` string would otherwise pass an empty string on
/// silently — the very bug #2954 fixed, minus the symptom.
pub(super) fn recorded_output_warning(sid: &str, payload: &serde_json::Value) -> Option<String> {
    if !payload.get("output").is_some_and(|v| v.is_string()) {
        return Some(format!(
            "step {sid}: its recorded result carries no output text; dependents get none"
        ));
    }
    recorded_output(payload).1.then(|| {
        format!(
            "step {sid}: only a {CHANNEL_EXCERPT_MAX_CHARS}-char excerpt of its output was \
             recorded; dependents get the excerpt, not the full output"
        )
    })
}
