//! Which retrieval routes a compression note may name.
//!
//! The default note names both the `mur_retrieve` tool and the `mur retrieve`
//! CLI, because a plain Claude Code session has only the binary. An agent
//! runtime is the opposite case: its sandbox usually cannot exec `mur`, but it
//! has a native `mur_retrieve` tool. A note that points it at the CLI sends it
//! to a door that is locked, so the runtime asks for [`RetrievalRoute::ToolOnly`].

use serde_json::Value;

use crate::CompressEngine;

/// Retrieval routes a note is allowed to mention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetrievalRoute {
    /// `mur_retrieve` tool and the `mur retrieve` CLI (default).
    ToolAndCli,
    /// `mur_retrieve` tool only.
    ToolOnly,
}

/// The CLI half of a retrieval note. Single source for both the producer
/// (`retrieval_note`) and the stripper below, so the two cannot drift.
pub(crate) fn cli_clause(hash: &str) -> String {
    format!(", or run `mur retrieve {hash}`")
}

/// [`crate::auto_compress_value_guarded`] whose notes name only the routes in
/// `route`.
pub fn auto_compress_value_guarded_routed(
    engine: &CompressEngine,
    value: &Value,
    query: Option<&str>,
    min_tokens: usize,
    is_error: bool,
    route: RetrievalRoute,
) -> Option<Value> {
    let out = crate::auto_compress_value_guarded(engine, value, query, min_tokens, is_error)?;
    Some(match route {
        RetrievalRoute::ToolAndCli => out,
        RetrievalRoute::ToolOnly => strip_cli(out),
    })
}

/// Remove every `cli_clause(<hash>)` from the strings in `v`, using the hash
/// each string itself carries.
fn strip_cli(v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(strip_cli_str(&s)),
        Value::Array(a) => Value::Array(a.into_iter().map(strip_cli).collect()),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (k, strip_cli(v))).collect()),
        other => other,
    }
}

fn strip_cli_str(s: &str) -> String {
    const MARK: &str = ", or run `mur retrieve ";
    let mut out = s.to_string();
    while let Some(start) = out.find(MARK) {
        let rest = &out[start + MARK.len()..];
        let Some(end) = rest.find('`') else { break };
        let clause = cli_clause(&rest[..end]);
        out.replace_range(start..start + clause.len(), "");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompressConfig, retrieval_note};
    use serde_json::json;

    fn engine() -> (tempfile::TempDir, CompressEngine) {
        let dir = tempfile::tempdir().unwrap();
        let eng = CompressEngine::new(dir.path().to_path_buf(), CompressConfig::default()).unwrap();
        (dir, eng)
    }

    fn big() -> Value {
        let body: String = (0..2_000)
            .map(|i| format!("line {i}: the quick brown fox jumps over the lazy dog\n"))
            .collect();
        json!({ "content": body })
    }

    #[test]
    fn default_note_names_both_routes() {
        let n = retrieval_note(Some("abc"), None);
        assert!(
            n.contains("mur_retrieve") && n.contains("`mur retrieve abc`"),
            "{n}"
        );
    }

    #[test]
    fn tool_only_note_has_tool_and_lacks_cli() {
        let (_d, eng) = engine();
        let out = auto_compress_value_guarded_routed(
            &eng,
            &big(),
            None,
            50,
            false,
            RetrievalRoute::ToolOnly,
        )
        .expect("should fire");
        let text = out.to_string();
        assert!(text.contains("mur_retrieve"), "{text}");
        assert!(!text.contains("`mur retrieve"), "{text}");
    }

    #[test]
    fn tool_and_cli_is_unchanged() {
        let (_d, eng) = engine();
        let a = auto_compress_value_guarded_routed(
            &eng,
            &big(),
            None,
            50,
            false,
            RetrievalRoute::ToolAndCli,
        )
        .unwrap();
        assert!(a.to_string().contains("`mur retrieve"));
    }

    #[test]
    fn strip_handles_query_form() {
        let n = retrieval_note(Some("h1"), Some("q"));
        let s = strip_cli_str(&n);
        assert!(s.contains("query=\"q\""));
        assert!(!s.contains("mur retrieve h1"), "{s}");
    }
}
