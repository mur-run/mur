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
/// The fields of one `hitl/pending` entry that a surface shows.
const PARKED_FIELDS: [&str; 2] = ["tool_name", "label"];

/// For one call of a `tool/approval_needed` prompt.
pub fn of_call(call: &Value) -> String {
    hash("call", &CALL_FIELDS, call)
}

/// For one entry of the `hitl/pending` listing, which has no tool input.
pub fn of_parked(entry: &Value) -> String {
    hash("parked", &PARKED_FIELDS, entry)
}

/// `kind` keeps the two forms apart. A missing field and `null` hash alike.
fn hash(kind: &str, fields: &[&str], v: &Value) -> String {
    let shown: serde_json::Map<String, Value> = fields
        .iter()
        .map(|f| (f.to_string(), v.get(*f).cloned().unwrap_or(Value::Null)))
        .collect();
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
        assert_ne!(of_parked(&entry), of_call(&entry));
        let mut other = entry.clone();
        other["label"] = json!("bash: rm");
        assert_ne!(of_parked(&other), of_parked(&entry));
    }
}
