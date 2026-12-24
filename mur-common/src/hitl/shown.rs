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
/// For one call of a `tool/approval_needed` prompt. A missing field and `null`
/// hash alike.
pub fn of_call(call: &Value) -> String {
    let shown: serde_json::Map<String, Value> = CALL_FIELDS
        .iter()
        .map(|f| (f.to_string(), call.get(*f).cloned().unwrap_or(Value::Null)))
        .collect();
    hash("call", shown.into())
}

/// For one entry of the `hitl/pending` listing, which has no tool input.
pub fn of_parked(tool_name: &str, label: &str) -> String {
    hash("parked", json!({ "tool_name": tool_name, "label": label }))
}

/// `kind` keeps the two forms apart.
fn hash(kind: &str, shown: Value) -> String {
    let canon = crate::canonical::canonical_json(&json!({ "kind": kind, "shown": shown }));
    hex::encode(Sha256::digest(&canon))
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
    fn a_listing_hash_never_stands_in_for_a_prompt_hash() {
        let entry = json!({ "tool_name": "bash", "label": "bash: ls" });
        assert_ne!(of_parked("bash", "bash: ls"), of_call(&entry));
        assert_ne!(of_parked("bash", "bash: ls"), of_parked("bash", "bash: rm"));
        assert_ne!(of_parked("bash", "bash: ls"), of_parked("sh", "bash: ls"));
    }
}
