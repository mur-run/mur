//! What a ledger row names: the one argument that identifies a tool call.

use super::{RUNAWAY_BACKSTOP, truncate};

/// Reduce a tool call's input to the one thing worth showing.
///
/// Each tool's own most-identifying argument, falling back to a short rendering
/// of the whole input for tools that aren't special-cased — a settlement is
/// unreadable if half its rows say `{"cwd":null,"timeout_secs":null,…}`.
pub fn describe_target(
    tool: &str,
    input: &serde_json::Value,
    vault: Option<&crate::secrets::SecretVault>,
) -> String {
    describe_target_with_result(tool, input, "", vault)
}

/// Reduce a tool call to a durable, recoverable identity.
///
/// Most tools are identified entirely by their input. Dispatch tools are the
/// exception: the useful identity is allocated by the executor and only
/// appears in the result. Keep that handle in the ledger so a later turn can
/// poll the job even if the conversational transcript is compacted.
///
/// `vault` is required on purpose (#2917): the target is saved with the
/// turn, so every caller has to say which values to mask.
pub fn describe_target_with_result(
    tool: &str,
    input: &serde_json::Value,
    result: &str,
    vault: Option<&crate::secrets::SecretVault>,
) -> String {
    let field = match tool {
        "bash" => "command",
        "write_file" | "edit_file" | "read_file" => "path",
        "fleet_run" => "fleet",
        _ => "",
    };
    let raw = if field.is_empty() {
        input.to_string()
    } else {
        input
            .get(field)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| input.to_string())
    };
    // Mask the whole untrimmed text first, then trim and cut: a trim or cut
    // through a value leaves a fragment that `mask` no longer matches (#2917).
    let raw = match vault {
        Some(v) => v.mask(&raw),
        None => std::borrow::Cow::Borrowed(raw.as_str()),
    };
    let raw = raw.trim();
    // No-argument calls (`{}`) carry no identifying target — an empty cell
    // reads better on the card than JSON punctuation.
    if raw == "{}" || raw == "null" {
        return String::new();
    }
    let target = truncate(raw, RUNAWAY_BACKSTOP);
    if tool != "fleet_run" {
        return target;
    }

    let Ok(handle) = serde_json::from_str::<serde_json::Value>(result) else {
        return target;
    };
    if handle.get("status").and_then(|v| v.as_str()) != Some("dispatched") {
        return target;
    }
    let Some(run_id) = handle
        .get("run_id")
        .and_then(|v| v.as_str())
        .filter(|id| !id.trim().is_empty())
    else {
        return target;
    };
    truncate(&format!("{target} → {run_id}"), RUNAWAY_BACKSTOP)
}

#[cfg(test)]
#[path = "describe_tests.rs"]
mod tests;
