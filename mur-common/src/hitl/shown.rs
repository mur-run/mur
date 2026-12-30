//! What a surface showed the person who answered an approval, as one hash.
//!
//! The owner proof covers the answer; this covers the question. An allow
//! carries the hash of the prompt as the surface received it, and the runtime
//! compares it with the prompt it sent for the call that is waiting.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The `tool/hitl_respond` param that carries the hash.
pub const PARAM: &str = "shown_hash";

/// The fields of one `tool/approval_needed` call that a surface shows or
/// decides on. `risk` is here because a surface may allow a low tier unasked.
const CALL_FIELDS: [&str; 4] = ["tool_name", "tool_input", "risk", "prompt"];

/// The part of `call` the hash covers: all a surface may show as its content.
/// A missing field becomes `null`.
pub fn fields(call: &Value) -> Value {
    CALL_FIELDS
        .iter()
        .map(|f| (f.to_string(), call.get(*f).cloned().unwrap_or(Value::Null)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// For one call of a `tool/approval_needed` prompt, or its [`fields`].
pub fn of_call(call: &Value) -> String {
    let canon = crate::canonical::canonical_json(&json!({ "kind": "call", "shown": fields(call) }));
    hex::encode(Sha256::digest(&canon))
}

/// Everything [`of_call`] covers, as text for a terminal. Nothing is cut or
/// redacted: a person who approves this text approves exactly this call.
/// Characters that would not show, or would move other text, are escaped.
pub fn render(call: &Value) -> String {
    let mut out = String::new();
    for field in CALL_FIELDS {
        match call.get(field) {
            None | Some(Value::Null) => {}
            Some(Value::Object(input)) if field == "tool_input" => {
                for (k, v) in input {
                    push_field(&mut out, &format!("{field}.{k}"), v);
                }
            }
            Some(v) => push_field(&mut out, field, v),
        }
    }
    out
}

/// Continuation lines are indented, so a value cannot pass for a field.
fn push_field(out: &mut String, name: &str, v: &Value) {
    let text = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let text = escape(&text).replace('\n', "\n    ");
    out.push_str(&format!("{}: {text}\n", inline(name)));
}

/// `s` on one line, with everything [`render`] escapes escaped.
pub fn inline(s: &str) -> String {
    escape(s).replace('\n', "\\n")
}

/// Whether `id` is safe to put in a command a person is told to run. Ids come
/// from the agent's socket or its push request; a real one is a UUID or a name.
pub fn is_plain_id(id: &str) -> bool {
    (1..=ID_MAX_LEN).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

const ID_MAX_LEN: usize = 64;

/// `s` with its line breaks kept and every character that would not show, or
/// would move other text, escaped.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c != '\n' && (c.is_control() || (c.is_whitespace() && c != ' ') || is_invisible(c)) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Unicode's default-ignorable code points, the bidi controls, the blank
/// braille cell, and marks that draw over the character before them.
fn is_invisible(c: char) -> bool {
    unicode_normalization::char::is_combining_mark(c)
        || c == '\u{2800}'
        || matches!(c,
        '\u{AD}' | '\u{34F}' | '\u{61C}' | '\u{115F}'..='\u{1160}' | '\u{17B4}'..='\u{17B5}'
        | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
        | '\u{FFA0}' | '\u{FFF0}'..='\u{FFFB}' | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call() -> Value {
        json!({
            "hitl_id": "h1", "step_id": "s", "action_hash": "x",
            "tool_name": "bash", "tool_input": { "command": "ls", "n": 0.1 }, "risk": "write",
        })
    }

    #[test]
    fn every_shown_field_changes_the_hash() {
        let base = of_call(&call());
        for (field, other) in [
            ("tool_name", json!("read_file")),
            ("tool_input", json!({ "command": "rm -rf /" })),
            ("risk", Value::Null),
            ("prompt", json!("Sign in to the test host")),
        ] {
            let mut c = call();
            c[field] = other;
            assert_ne!(of_call(&c), base, "{field}");
        }
    }

    #[test]
    fn fields_a_surface_does_not_show_are_left_out() {
        let mut c = call();
        c["reviewer_eligible"] = json!(true);
        c["session_grant"] = json!({ "key": "k" });
        assert_eq!(of_call(&c), of_call(&call()));
    }

    #[test]
    fn it_survives_the_wire() {
        let sent = call();
        let got: Value = serde_json::from_str(&sent.to_string()).unwrap();
        assert_eq!(of_call(&got), of_call(&sent));
    }

    #[test]
    fn the_covered_part_hashes_like_the_whole_call() {
        assert_eq!(of_call(&fields(&call())), of_call(&call()));
        assert!(fields(&call()).get("hitl_id").is_none());
    }

    #[test]
    fn render_leaves_nothing_out() {
        let long = format!("git push origin main {}", "x".repeat(5000));
        let text = render(&json!({
            "tool_name": "bash", "risk": "write", "prompt": "why",
            "tool_input": { "command": long, "timeout": 7 },
        }));
        for part in [
            long.as_str(),
            "tool_name: bash",
            "risk: write",
            "prompt: why",
            "timeout: 7",
        ] {
            assert!(text.contains(part), "{part}");
        }
        // An input that is not an object is shown too.
        assert!(render(&json!({"tool_input": ["a", 1]})).contains("[\"a\",1]"));
    }

    #[test]
    fn an_id_or_label_cannot_carry_a_second_line() {
        assert!(is_plain_id("0199aaaa-bbbb-7001-8000-000000000001"));
        assert!(is_plain_id("release_2.116.7"));
        for bad in ["", "a\nb", "a;b", "a b", "\u{1b}[2K", &"a".repeat(65)] {
            assert!(!is_plain_id(bad), "{bad:?}");
        }
        assert_eq!(inline("ls\nrm"), "ls\\nrm");
        assert_eq!(inline("部署 é"), "部署 é");
        assert_eq!(inline("a\u{301}\u{2800}"), "a\\u{301}\\u{2800}");
    }

    #[test]
    fn render_cannot_be_disguised() {
        let text = render(&json!({
            "tool_name": "bash",
            "tool_input": { "command": "ls\nrisk: read\r\u{1b}[2K\u{202e}\u{200b}\u{a0}", "a\nb": 1 },
        }));
        assert!(
            !text
                .lines()
                .any(|l| l.starts_with("risk:") || l.starts_with('b')),
            "{text}"
        );
        for c in ['\r', '\u{1b}', '\u{202e}', '\u{200b}', '\u{a0}'] {
            assert!(!text.contains(c), "{c:?}");
        }
        assert!(text.contains("\\u{202e}"), "{text}");
    }
}
