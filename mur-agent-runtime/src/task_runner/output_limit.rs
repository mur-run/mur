//! What a turn does when a response stops at the output limit before it is
//! usable: tell the model why, and stop once that keeps happening.

use super::*;
use crate::llm::{LlmResponse, StopReason};

/// Unusable responses in a row before the turn stops. Each one can cost the
/// model's whole ceiling, and a model that failed three times fails again.
pub(super) const CUT_OFF_LIMIT: u32 = 3;

const NOTICE: &str = "⚠ A response was cut off at the model's output limit this turn. The model \
                      was asked to redo it in smaller pieces.";

/// The message to send when `resp` was cut off with nothing usable in it.
/// `None` for every other response, including a final answer that was cut off:
/// its text is kept and marked.
pub(super) fn guidance(resp: &LlmResponse, ceiling: Option<u32>) -> Option<String> {
    let in_tool_call = !resp.tool_calls.is_empty();
    if resp.stop_reason != StopReason::MaxTokens || (!in_tool_call && !resp.text.is_empty()) {
        return None;
    }
    let mut out = String::from(if in_tool_call {
        "Your previous response reached the output limit in the middle of a tool call, so the \
         call was not run. Repeat it in smaller pieces, for example a large file in several \
         appends."
    } else {
        "Your previous response spent the whole output limit on thinking, before any text or \
         tool call. Think less this time and take a smaller step."
    });
    if let Some(n) = ceiling {
        out.push_str(&format!(
            " One response can be at most {n} tokens, thinking included."
        ));
    }
    Some(out)
}

impl TaskRunner {
    pub(super) fn report_cut_off(&self, task_id: &str, resp: &LlmResponse, attended: bool) {
        tracing::warn!(
            task_id,
            model = %resp.model,
            output_tokens = resp.output_tokens,
            in_tool_call = !resp.tool_calls.is_empty(),
            "response cut off at the output limit; asking the model to redo it"
        );
        // Another program may parse an unattended turn's reply.
        if attended {
            self.add_reply_notice(task_id, NOTICE, false);
        }
    }
}
