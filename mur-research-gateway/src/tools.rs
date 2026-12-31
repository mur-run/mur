// mur-research-gateway/src/tools.rs
use serde::Serialize;

/// MCP tool definition returned by tools/list.
#[derive(Debug, Clone, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")] // MCP wire protocol is camelCase
    pub input_schema: serde_json::Value,
}

/// Wire name of the read-only page tool. Deep-research provisioning exempts
/// this tool from result compression, so it must match exactly.
pub const FETCH_TOOL: &str = mur_common::research_gateway::RESEARCH_GATEWAY_FETCH_TOOL;

/// Wire name of the search tool.
pub const SEARCH_TOOL: &str = mur_common::research_gateway::RESEARCH_GATEWAY_SEARCH_TOOL;

/// The two read-only verbs workers may call. No navigation, no POST.
pub fn all_tools() -> Vec<Tool> {
    vec![
        Tool {
            name: SEARCH_TOOL.into(),
            description: "Web search. Returns [{title,url,snippet}]. Read-only.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "number"}
                },
                "required": ["query"]
            }),
        },
        Tool {
            name: FETCH_TOOL.into(),
            description: "Fetch one URL's readable text, following redirects. Reads PDFs that \
                have a text layer (leave `render` off for them). Fails on error pages, \
                scanned PDFs and other non-text content. Read-only GET. SSRF-guarded. \
                Long pages come back in pages: when the result has `next_start_index`, \
                call fetch again with `start_index` set to it and `expect_digest` set to \
                the previous `content_digest`. If the result says `content_changed`, the \
                page changed between reads — restart from start_index=0."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "render": {"type": "boolean"},
                    "chrome": {"type": "boolean"},
                    "start_index": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Character offset of the page to return (default 0)."
                    },
                    "expect_digest": {
                        "type": "string",
                        "description": "content_digest of the previous page, to detect a changed document."
                    }
                },
                "required": ["url"]
            }),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declares_search_and_fetch() {
        let names: Vec<_> = all_tools().into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec![SEARCH_TOOL, FETCH_TOOL]);
    }

    #[test]
    fn fetch_schema_declares_paging_arguments() {
        let fetch = all_tools()
            .into_iter()
            .find(|t| t.name == FETCH_TOOL)
            .unwrap();
        let props = &fetch.input_schema["properties"];
        assert_eq!(props["start_index"]["type"], "integer");
        assert_eq!(props["expect_digest"]["type"], "string");
        assert!(fetch.description.contains("start_index"));
    }
}
