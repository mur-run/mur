//! #2951 review: what a turn tells the gateway reaches the request the model
//! client is handed, and the bash route is judged on this turn's PATH.

use super::*;
use crate::hooks::builder::RetrieveRoutes;
use crate::hooks::mur_route::{CLI, MurCliRoute};
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse, ToolDef};

/// Records the `retrievable` each request carried, then ends the turn.
#[derive(Default)]
struct Recording(Mutex<Vec<Option<bool>>>);

#[async_trait::async_trait]
impl LlmClient for Recording {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        self.0.lock().unwrap().push(req.retrievable);
        assert!(
            req.tools.iter().any(|t| t.name == crate::tools::bash::BASH),
            "the fixture must offer bash, or the route is not tested"
        );
        Ok(end_turn_response("ok"))
    }
    fn model_name(&self) -> &str {
        "recording"
    }
}

/// Offered to the model as `bash`; never called.
struct BashDef;

#[async_trait::async_trait]
impl crate::tools::ToolExecutor for BashDef {
    fn name(&self) -> &str {
        crate::tools::bash::BASH
    }
    fn def(&self) -> ToolDef {
        ToolDef {
            name: crate::tools::bash::BASH.into(),
            description: String::new(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        Ok(String::new().into())
    }
}

/// A bash route that runs `mur` wherever it is on PATH (spawn: any).
fn bash_route(home: &std::path::Path) -> RetrieveRoutes {
    let mut p = mur_common::agent::AgentProfile::default_for_tests();
    p.entitlements.processes.spawn.mode = mur_common::agent::SpawnMode::Any;
    RetrieveRoutes {
        mcp: false,
        bash: MurCliRoute::new(&p, home, std::ffi::OsStr::new(".")),
    }
}

/// One turn whose bash child gets `path` (through the vault), returning
/// what its request said.
async fn turn_with_path(path: &std::path::Path) -> Vec<Option<bool>> {
    let home = tempfile::tempdir().unwrap();
    let llm = Arc::new(Recording::default());
    let vault = Arc::new(crate::secrets::SecretVault::new());
    vault.set("PATH", &path.to_string_lossy()).unwrap();
    let cwd = crate::tools::fs_policy::SessionCwd::new(home.path().to_path_buf());
    // The agentic loop (the turn that offers tools) runs only with an
    // approvals channel; without one the runner takes the tools-free step.
    let approvals = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let runner = TaskRunner::with_llm(llm.clone())
        .with_pending_approvals(approvals)
        .with_tools(vec![Arc::new(BashDef)])
        .with_tools_policy(vec![mur_common::agent::ToolRule {
            pattern: crate::tools::bash::BASH.into(),
            policy: mur_common::agent::ToolPolicy::Allow,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }])
        .with_secrets(vault)
        .with_session_cwd(cwd, vec![home.path().to_string_lossy().into_owned()])
        .with_retrieve_routes(bash_route(home.path()));
    let _ = runner.run_sync(user_turn("hi", "t-retrieve", None)).await;
    llm.0.lock().unwrap().clone()
}

#[tokio::test]
async fn the_bash_route_is_judged_on_this_turns_path() {
    let with_mur = tempfile::tempdir().unwrap();
    let f = with_mur.path().join(CLI);
    std::fs::write(&f, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let without = tempfile::tempdir().unwrap();

    assert_eq!(turn_with_path(with_mur.path()).await, vec![Some(true)]);
    assert_eq!(turn_with_path(without.path()).await, vec![Some(false)]);
}
