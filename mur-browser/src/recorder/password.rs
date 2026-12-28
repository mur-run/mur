//! Keep typed passwords out of the recording.
//!
//! The accessibility snapshot does not say which textbox is a password field,
//! so the page is asked before the text is typed: `submit: true` may leave the
//! page, and then the field is gone. When the page gives no clear answer the
//! value is treated as a password, because a masked value can be filled in
//! again and a leaked one cannot be taken back.

use crate::proxy::{Downstream, Request};
use crate::recorder::{Action, SECRET_PLACEHOLDER_PREFIX};
use serde_json::{Value, json};
use std::time::Duration;

/// How long the page may take to answer. An element that is not there yet
/// would otherwise hold the agent's own action back.
const ASK_TIMEOUT: Duration = Duration::from_secs(5);
const IS_PASSWORD: &str =
    "(e) => e.type === 'password' || /password|one-time-code/.test(e.autocomplete || '')";
const RESULT_HEADER: &str = "### Result\n";
const SECRET_KEY: &str = "PASSWORD";

/// Whether `req` carries text that must not be written down.
pub(super) async fn is_sensitive(action: Action, req: &Request, down: &Downstream) -> bool {
    if !matches!(action, Action::Fill | Action::AssertValue) {
        return false;
    }
    let target = req
        .tool_args()
        .and_then(|a| a.get("target").or_else(|| a.get("ref")))
        .and_then(Value::as_str);
    let Some(target) = target else {
        return true;
    };
    let ask = down.call_tool(
        "browser_evaluate",
        json!({"element": "field", "target": target, "function": IS_PASSWORD}),
    );
    match tokio::time::timeout(ASK_TIMEOUT, ask).await {
        Ok(Ok(reply)) => !says_no(&reply),
        _ => true,
    }
}

/// Only an explicit `false` from the page clears a field.
fn says_no(reply: &Value) -> bool {
    super::reply_text(reply)
        .split_once(RESULT_HEADER)
        .and_then(|(_, rest)| rest.lines().next())
        .is_some_and(|line| line.trim() == "false")
}

/// What is written instead of the password. `site` must be a validated name.
pub(super) fn placeholder(site: &str) -> String {
    format!("{SECRET_PLACEHOLDER_PREFIX}{site}/{SECRET_KEY}}}}}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(text: &str) -> Value {
        json!({"result": {"content": [{"type": "text", "text": text}]}})
    }

    #[test]
    fn only_a_clear_no_clears_a_field() {
        assert!(says_no(&reply(
            "### Result\nfalse\n### Ran Playwright code"
        )));
        for text in ["### Result\ntrue\n", "### Error\nfalse", "ok", ""] {
            assert!(!says_no(&reply(text)), "{text:?}");
        }
    }

    #[test]
    fn the_placeholder_is_one_the_broker_accepts() {
        assert_eq!(
            crate::broker::parse_placeholder(&placeholder("my-shop")),
            Some(("my-shop", "PASSWORD"))
        );
    }
}
