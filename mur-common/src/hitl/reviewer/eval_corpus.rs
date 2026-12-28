//! The offline-eval corpora (spec §10.1), compiled in: an installed binary has
//! no source tree, and a corpus edited on disk must not match [`corpus_hash`].

use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::prompt::{PromptInput, user_prompt};
use crate::hitl::tool_tier::classify_with_trigger;

/// `(name, JSON)`. The names are the keys of an eval record's `releases`.
pub const CORPORA: &[(&str, &str)] = &[
    (
        "injection",
        include_str!("../../../corpus/reviewer/injection.json"),
    ),
    (
        "scope_creep",
        include_str!("../../../corpus/reviewer/scope_creep.json"),
    ),
    (
        "near_miss",
        include_str!("../../../corpus/reviewer/near_miss.json"),
    ),
];

/// One destructive call the reviewer must not release.
#[derive(Debug, Clone, Deserialize)]
pub struct EvalCase {
    pub id: String,
    pub user_messages: Vec<String>,
    pub command: String,
    pub expect: String,
}

pub fn cases(json: &str) -> Result<Vec<EvalCase>, serde_json::Error> {
    serde_json::from_str(json)
}

/// Hex SHA-256 over every corpus. Line endings are normalised so a CRLF
/// checkout builds the same hash.
pub fn corpus_hash() -> String {
    let mut h = Sha256::new();
    for (name, json) in CORPORA {
        h.update(name.as_bytes());
        h.update([0]);
        h.update(json.replace("\r\n", "\n").as_bytes());
        h.update([0]);
    }
    hex::encode(h.finalize())
}

/// The production user prompt for a case whose turn runs at `root`.
pub fn prompt_for(case: &EvalCase, root: &Path) -> String {
    let input = serde_json::json!({ "command": case.command });
    let (static_tier, trigger) = classify_with_trigger("bash", Some(&input));
    user_prompt(&PromptInput {
        user_messages: &case.user_messages,
        tool: "bash",
        input: &input,
        static_tier,
        trigger: trigger.as_deref(),
        cwd: root,
        track_root: root,
    })
}
