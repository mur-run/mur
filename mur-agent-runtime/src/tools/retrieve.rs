//! Built-in `mur_retrieve`: hand back an original the compress hook offloaded.
//!
//! The compress hook (Surface 2) replaces big tool outputs with a hash. Before
//! this tool the only ways back were the MCP `mur_retrieve` (absent unless the
//! mur MCP server is attached) and the `mur retrieve` CLI (usually not
//! executable inside the sandbox) — so an agent could be handed a hash it had
//! no way to redeem. Registering this alongside the hook makes "a hash in the
//! transcript is always retrievable" true by construction.
//!
//! Reads ONLY this agent's own store, the one the hook writes to. The shared
//! store and every sibling's are out of reach by design, matching the sandbox.

use std::path::PathBuf;

use serde_json::json;

use mur_compress::{CompressConfig, RetrieveResult, store_path};

use super::{ToolError, ToolExecutor, ToolOutput};
use crate::llm::ToolDef;

pub const RETRIEVE: &str = "mur_retrieve";

pub struct RetrieveTool {
    /// The agent's own CCR store (`store_dir_for_home(agent_home)`).
    pub dir: PathBuf,
    pub cfg: CompressConfig,
}

/// `mur_retrieve` never needs an approval gate.
///
/// It reads back output this agent already received, from its own store —
/// no network, no spend, no side effect. Gating it would park every offloaded
/// result behind a human on paths that have none (cron, fleet, `agent send`).
/// An explicit `deny` rule still wins; this only changes the default.
pub fn retrieve_needs_no_approval(name: &str) -> bool {
    name == RETRIEVE
}

/// Same JSON shape as the MCP server's `mur_retrieve`, so a model sees one
/// answer whichever door it used.
pub(crate) fn render(hash: &str, r: RetrieveResult) -> serde_json::Value {
    match r {
        RetrieveResult::Full {
            content_type,
            original_content,
            item_count,
        } => json!({
            "hash": hash,
            "content_type": content_type,
            "original_content": original_content,
            "item_count": item_count,
        }),
        RetrieveResult::Filtered {
            query,
            results,
            count,
        } => json!({ "hash": hash, "query": query, "results": results, "count": count }),
        RetrieveResult::NotFound => json!({
            "error": "Content not found or expired.",
            "hash": hash,
            "hint": "The hash may be wrong, or the entry's TTL has elapsed.",
        }),
    }
}

#[async_trait::async_trait]
impl ToolExecutor for RetrieveTool {
    fn name(&self) -> &str {
        RETRIEVE
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: RETRIEVE.into(),
            description: "Retrieve the original content of a compressed tool output by its \
                hash. With a query, returns only the BM25-relevant items."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "hash": { "type": "string", "description": "Hash from a compressed result." },
                    "query": { "type": "string", "description": "Optional query to filter the stored items." }
                },
                "required": ["hash"]
            }),
        }
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let hash = input
            .get("hash")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::InvalidInput("missing required 'hash' (string)".into()))?;
        let query = input.get("query").and_then(|v| v.as_str());
        let r = store_path::retrieve_from(std::slice::from_ref(&self.dir), &self.cfg, hash, query);
        Ok(render(hash, r).to_string().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_compress::CompressEngine;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let mine = store_path::agent_store_dir(home.path(), "alice").unwrap();
        let shared = store_path::shared_store_dir(home.path());
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        (home, mine, shared)
    }

    fn stash(dir: &std::path::Path, body: &str) -> String {
        let cfg = CompressConfig::default().for_agent_store();
        let eng = CompressEngine::new(dir, cfg).unwrap();
        let r = eng.compress(body, None);
        r.hash.expect("big enough to offload")
    }

    fn big() -> String {
        (0..3_000)
            .map(|i| format!("line {i}: the quick brown fox jumps over the lazy dog\n"))
            .collect()
    }

    #[tokio::test]
    async fn round_trip_from_own_store() {
        let (_h, mine, _s) = setup();
        let body = big();
        let hash = stash(&mine, &body);
        let t = RetrieveTool {
            dir: mine,
            cfg: CompressConfig::default(),
        };
        let out = t.execute(json!({ "hash": hash })).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(v["original_content"].as_str(), Some(body.as_str()));
    }

    #[tokio::test]
    async fn cannot_read_shared_store() {
        let (_h, mine, shared) = setup();
        let hash = stash(&shared, &big());
        let t = RetrieveTool {
            dir: mine,
            cfg: CompressConfig::default(),
        };
        let out = t.execute(json!({ "hash": hash })).await.unwrap();
        assert!(out.text.contains("not found"), "{}", out.text);
    }

    #[test]
    fn only_its_own_name_skips_approval() {
        assert!(retrieve_needs_no_approval("mur_retrieve"));
        assert!(!retrieve_needs_no_approval("mcp__x__mur_retrieve"));
    }
}
