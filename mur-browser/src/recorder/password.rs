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
/// Whether the text goes into a password field. Playwright fills the control
/// of a label, and typed key by key the text goes to the focused element when
/// the target cannot take the focus, so a target that is not itself a field is
/// judged by both. Without a target only the focus is judged.
///
/// A page that hides its focus counts as a password field. That is a frame of
/// another site, or a closed shadow root: it shows as focus on an element that
/// cannot take any. A closed root on an element with a `tabindex` of its own
/// looks like any other widget and is not noticed.
const IS_PASSWORD: &str = "(e) => {
  const secret = (f) => !!f && (f.type === 'password' || /password|one-time-code/.test(f.autocomplete || ''));
  const focusIsSecret = () => {
    let f = window.top.document.activeElement;
    while (f) {
      if (f.tagName === 'IFRAME' || f.tagName === 'FRAME') {
        if (!f.contentDocument) return true;
        f = f.contentDocument.activeElement;
      } else if (f.shadowRoot && f.shadowRoot.activeElement) {
        f = f.shadowRoot.activeElement;
      } else {
        break;
      }
    }
    const hidden = !!f && f !== f.ownerDocument.body
      && f.tabIndex < 0 && !f.hasAttribute('tabindex') && !f.isContentEditable;
    return hidden || secret(f);
  };
  if (!e) return focusIsSecret();
  if (secret(e)) return true;
  if (e.matches('input, textarea, select') || e.isContentEditable) return false;
  const label = e.closest('label');
  return secret(label && label.control) || focusIsSecret();
}";
/// Held with another key, these make a shortcut, which types nothing.
const SHORTCUT_MODIFIERS: [&str; 4] = ["Control", "Meta", "ControlOrMeta", "Alt"];
const SHIFT: &str = "Shift";
/// Keys that type no character. Any other key is assumed to type one.
const SILENT_KEYS: [&str; 15] = [
    "Enter",
    "NumpadEnter",
    "Tab",
    "Escape",
    "Backspace",
    "Delete",
    "Insert",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "ArrowUp",
    "ArrowDown",
    "ArrowLeft",
    "ArrowRight",
];
const RESULT_HEADER: &str = "### Result\n";
const SECRET_KEY: &str = "PASSWORD";

/// Whether `req` carries text that must not be written down.
pub(super) async fn is_sensitive(action: Action, req: &Request, down: &Downstream) -> bool {
    let arg = |name: &str| req.tool_args()?.get(name)?.as_str();
    let question = match action {
        Action::Fill | Action::AssertValue => {
            let Some(target) = arg("target").or_else(|| arg("ref")) else {
                return true;
            };
            json!({"element": "field", "target": target, "function": IS_PASSWORD})
        }
        Action::Press if arg("key").is_some_and(types_a_character) => {
            json!({"function": IS_PASSWORD})
        }
        _ => return false,
    };
    let ask = down.call_tool("browser_evaluate", question);
    match tokio::time::timeout(ASK_TIMEOUT, ask).await {
        Ok(Ok(reply)) => !says_no(&reply),
        _ => true,
    }
}

/// Whether pressing `key` (Playwright syntax, `Shift+A`) can type a character.
fn types_a_character(key: &str) -> bool {
    let (held, last) = key.rsplit_once('+').unwrap_or(("", key));
    let held: Vec<_> = held.split('+').filter(|k| !k.is_empty()).collect();
    let is_shortcut_modifier = |k: &str| SHORTCUT_MODIFIERS.contains(&k);
    // Playwright also types a held key that is not a modifier (`a+b`).
    if held.iter().any(|k| *k != SHIFT && !is_shortcut_modifier(k)) {
        return true;
    }
    let is_function_key = last
        .strip_prefix('F')
        .is_some_and(|n| n.parse::<u8>().is_ok());
    let silent = SILENT_KEYS.contains(&last)
        || is_function_key
        || last == SHIFT
        || is_shortcut_modifier(last);
    !silent && !held.iter().any(|k| is_shortcut_modifier(k))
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
    fn keys_that_can_spell_a_password_are_told_apart() {
        for key in [
            "a",
            "7",
            "+",
            "Shift++",
            "Shift+A",
            "KeyA",
            "Digit7",
            "Space",
            "F",
            "a+b",
            "a+Tab",
            "Control+a+b",
            "密",
        ] {
            assert!(types_a_character(key), "{key}");
        }
        for key in [
            "Enter",
            "Tab",
            "Shift+Tab",
            "ArrowLeft",
            "F5",
            "Control+a",
            "Shift+Meta+z",
            "Shift",
        ] {
            assert!(!types_a_character(key), "{key}");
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
