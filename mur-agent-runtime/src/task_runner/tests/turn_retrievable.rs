//! #2951 review: what a turn tells the gateway reaches the request the model
//! client is handed, and the bash route is judged on this turn's PATH.

use super::*;
use crate::hooks::builder::RetrieveRoutes;
use crate::hooks::mur_route::{CLI, MurCliRoute};
use crate::llm::{LlmClient, LlmError, LlmRequest, LlmResponse, ToolDef};

/// Records the `retrievable` each request carried, then ends the turn.
#[derive(Default)]
struct Recording(Mutex<Vec<Option<bool>>>);

/// Records `(offers tools, retrievable)` for every request, so the
/// graceful-exit summary can be told apart from a work turn.
#[derive(Default)]
struct RecordingAll(Mutex<Vec<(bool, Option<bool>)>>);

#[async_trait::async_trait]
impl LlmClient for RecordingAll {
    async fn generate(&self, req: LlmRequest) -> Result<LlmResponse, LlmError> {
        self.0
            .lock()
            .unwrap()
            .push((!req.tools.is_empty(), req.retrievable));
        Ok(end_turn_response("summary"))
    }
    fn model_name(&self) -> &str {
        "recording-all"
    }
}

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
        mcp_tools: Vec::new(),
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

/// #2951 review r2 (A), at the real call site: an unattended turn whose
/// deadline has already passed makes exactly one request — the graceful-exit
/// summary, which offers no tools — and it must say `0` even for an agent
/// whose bash route is reachable, because nothing in it can open a hash.
#[tokio::test]
async fn the_graceful_exit_summary_says_it_cannot_retrieve() {
    let home = tempfile::tempdir().unwrap();
    let with_mur = tempfile::tempdir().unwrap();
    let f = with_mur.path().join(CLI);
    std::fs::write(&f, b"").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let llm = Arc::new(RecordingAll::default());
    let vault = Arc::new(crate::secrets::SecretVault::new());
    vault
        .set("PATH", &with_mur.path().to_string_lossy())
        .unwrap();
    let cwd = crate::tools::fs_policy::SessionCwd::new(home.path().to_path_buf());
    let runner = TaskRunner::with_llm(llm.clone())
        .with_pending_approvals(empty_pending_approvals())
        .with_tools(vec![Arc::new(BashDef)])
        .with_tools_policy(vec![mur_common::agent::ToolRule {
            pattern: crate::tools::bash::BASH.into(),
            policy: mur_common::agent::ToolPolicy::Allow,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }])
        .with_secrets(vault)
        .with_session_cwd(cwd, vec![home.path().to_string_lossy().into_owned()])
        .with_retrieve_routes(bash_route(home.path()))
        .with_limits(
            mur_common::limits::Limits::default(),
            Some(mur_common::limits::Limits {
                deadline: Some("0s".into()),
                stuck: None,
                cost_usd: None,
            }),
        );
    let mut spec = user_turn("hi", "t-summary", None);
    spec.attended = false;
    let _ = runner.run_sync(spec).await;
    assert_eq!(*llm.0.lock().unwrap(), vec![(false, Some(false))]);
}
