//! Retrieval notes, and which routes they may name.
//!
//! The default note names both the `mur_retrieve` tool and the `mur retrieve`
//! CLI, because a plain Claude Code session has only the binary. An agent
//! runtime is the opposite case: its sandbox usually cannot exec `mur`, but it
//! has a native `mur_retrieve` tool. A note that points it at the CLI sends it
//! to a door that is locked, so the runtime sets [`RetrievalRoute::ToolOnly`]
//! on its engine. The route is applied where the note is built; compressed
//! output is never rewritten afterwards, so tool content that merely looks
//! like a note is left alone.

/// Retrieval routes a note is allowed to mention.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RetrievalRoute {
    /// `mur_retrieve` tool and the `mur retrieve` CLI (default).
    #[default]
    ToolAndCli,
    /// `mur_retrieve` tool only.
    ToolOnly,
}

/// [`retrieval_note`] naming only the routes in `route`.
pub(crate) fn note(hash: Option<&str>, query: Option<&str>, route: RetrievalRoute) -> String {
    let Some(h) = hash else {
        return "Output densified in place; nothing offloaded.".to_string();
    };
    let query = query.map_or(String::new(), |q| format!(" (optionally query=\"{q}\")"));
    let cli = match route {
        RetrievalRoute::ToolAndCli => format!(", or run `mur retrieve {h}`"),
        RetrievalRoute::ToolOnly => String::new(),
    };
    format!(
        "Large output compressed; original stored. Call mur_retrieve with hash=\"{h}\"{query}{cli}, for the full result."
    )
}

pub(crate) fn note_with_errors(
    hash: Option<&str>,
    query: Option<&str>,
    error_count: usize,
    route: RetrievalRoute,
) -> String {
    let base = note(hash, query, route);
    if error_count > 0 {
        format!("{} {base}", crate::auto::error_warning(error_count))
    } else {
        base
    }
}

/// Model-readable hint describing how to recover the full content.
///
/// Names both routes on purpose. The `mur_retrieve` tool exists only where the
/// mur MCP server is connected; a plain Claude Code CLI session has to shell
/// out to the binary, and a note that mentions only the tool sends that reader
/// looking for something it does not have.
pub fn retrieval_note(hash: Option<&str>, query: Option<&str>) -> String {
    note(hash, query, RetrievalRoute::ToolAndCli)
}

/// [`retrieval_note`], leading with a hard warning when `error_count > 0` so
/// the offloaded result is never read as success before retrieval.
pub fn retrieval_note_with_errors(
    hash: Option<&str>,
    query: Option<&str>,
    error_count: usize,
) -> String {
    note_with_errors(hash, query, error_count, RetrievalRoute::ToolAndCli)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompressConfig, CompressEngine, auto_compress_value_guarded};
    use serde_json::json;

    const LOOKALIKE: &str = "docs say: , or run `mur retrieve example`";

    fn run(route: RetrievalRoute) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let eng = CompressEngine::new(dir.path().to_path_buf(), CompressConfig::default())
            .unwrap()
            .with_retrieval_route(route);
        let body: String = (0..2_000)
            .map(|i| format!("line {i}: the quick brown fox jumps over the lazy dog\n"))
            .collect();
        let value = json!({ "content": body, "meta": LOOKALIKE });
        auto_compress_value_guarded(&eng, &value, None, 50, false).expect("should fire")
    }

    #[test]
    fn tool_only_note_lacks_cli_and_leaves_tool_content_alone() {
        let out = run(RetrievalRoute::ToolOnly);
        assert_eq!(out["meta"], LOOKALIKE);
        let note = out["content"].to_string();
        assert!(note.contains("mur_retrieve"), "{note}");
        assert!(!note.contains("`mur retrieve"), "{note}");
    }

    #[test]
    fn default_route_names_both() {
        assert!(
            run(RetrievalRoute::ToolAndCli)["content"]
                .to_string()
                .contains("`mur retrieve")
        );
    }

    #[test]
    fn query_form_keeps_the_query() {
        let n = note(Some("h1"), Some("q"), RetrievalRoute::ToolOnly);
        assert!(
            n.contains("query=\"q\"") && !n.contains("mur retrieve h1"),
            "{n}"
        );
    }
}
