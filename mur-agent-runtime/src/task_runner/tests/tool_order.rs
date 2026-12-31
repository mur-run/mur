//! The tool definitions open the cached prompt prefix (tools, then system,
//! then messages), and the cache matches bytes. So the block a runner sends
//! must depend on which tools it has and on nothing else: not on the order
//! they were registered in, which at boot comes out of a `HashMap` and is
//! different in every process.

use super::*;

/// Records the tool definitions of every request, serialized: the bytes an
/// adapter builds its `tools` array from.
struct ToolsBlockLog {
    inner: crate::llm::stub::SequenceLlm,
    blocks: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for ToolsBlockLog {
    async fn generate(
        &self,
        req: crate::llm::LlmRequest,
    ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
        self.blocks
            .lock()
            .unwrap()
            .push(serde_json::to_string(&req.tools).unwrap());
        self.inner.generate(req).await
    }
    fn model_name(&self) -> &str {
        "tools-block-log"
    }
}

/// A tool whose description and schema name it, so two tools in swapped
/// places are different bytes and not only different names.
struct Described(&'static str);

#[async_trait::async_trait]
impl crate::tools::ToolExecutor for Described {
    fn name(&self) -> &str {
        self.0
    }
    fn def(&self) -> crate::llm::ToolDef {
        crate::llm::ToolDef {
            name: self.0.into(),
            description: format!("the {} tool", self.0),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { self.0: { "type": "string" } },
            }),
        }
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        Ok("ran".to_string().into())
    }
}

/// Built-ins and two MCP servers, in an order that is neither sorted nor
/// reverse-sorted.
const REGISTERED: [&str; 5] = [
    "read_file",
    "bash",
    "mcp__b__go",
    "write_file",
    "mcp__a__go",
];

/// The tools block of the one request a runner makes after registering
/// `names` in that order.
async fn tools_block_of(names: &[&'static str]) -> String {
    let blocks = Arc::new(Mutex::new(Vec::new()));
    let runner = TaskRunner::with_llm(Arc::new(ToolsBlockLog {
        inner: crate::llm::stub::SequenceLlm::new(vec![end_turn_response("hi")]),
        blocks: blocks.clone(),
    }))
    .with_tools(
        names
            .iter()
            .map(|n| Arc::new(Described(n)) as Arc<dyn crate::tools::ToolExecutor>)
            .collect(),
    )
    .with_pending_approvals(empty_pending_approvals());
    let outcome = runner.run_sync(loop_spec("plain")).await;
    assert!(matches!(outcome, TaskOutcome::Completed(_)), "{outcome:?}");
    let blocks = blocks.lock().unwrap();
    assert_eq!(blocks.len(), 1, "one request reached the model: {blocks:?}");
    blocks[0].clone()
}

fn names_in(block: &str) -> Vec<String> {
    let defs: Vec<crate::llm::ToolDef> = serde_json::from_str(block).unwrap();
    defs.into_iter().map(|d| d.name).collect()
}

/// Two runners that hold the same tools send the same bytes. Registration
/// order stands in for the process here: boot hands the runner its tools in
/// `HashMap` order, which is random in each process.
#[tokio::test]
async fn the_tools_block_is_the_same_bytes_whatever_order_the_tools_were_registered_in() {
    let as_registered = tools_block_of(&REGISTERED).await;

    let mut reversed = REGISTERED;
    reversed.reverse();
    assert_eq!(
        as_registered,
        tools_block_of(&reversed).await,
        "registered in reverse"
    );

    let mut rotated = REGISTERED;
    rotated.rotate_left(2);
    assert_eq!(
        as_registered,
        tools_block_of(&rotated).await,
        "registered from the third tool on"
    );
}

/// The order itself: by name, byte-wise. It needs no table of built-ins to
/// keep up to date, and it keeps one MCP server's tools together.
#[tokio::test]
async fn tools_are_offered_in_name_order() {
    assert_eq!(
        names_in(&tools_block_of(&REGISTERED).await),
        [
            "bash",
            "mcp__a__go",
            "mcp__b__go",
            "read_file",
            "write_file"
        ]
    );
}
