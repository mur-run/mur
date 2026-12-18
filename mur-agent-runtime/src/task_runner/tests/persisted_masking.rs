//! #2917: what a turn leaves on disk — its ledger `target` and a failed
//! call's `error` — carries the vault's tag, never the value, and a cut
//! never leaves a prefix of one behind.

use super::*;
use crate::hitl::store::{DecisionStore, Settled};
use crate::turn_ledger::{RUNAWAY_BACKSTOP, ToolMemory};
use mur_common::agent::ToolPolicy;

const SECRET: &str = "sk-probe-abcdefghijklmnop";
const TAG: &str = "[SECRET:PROBE_TOKEN]";
/// Shortest prefix of `SECRET` that counts as a leak: `sk-p` alone is too
/// generic to prove anything, `sk-pr` and longer only comes from the value.
const MIN_FRAGMENT: usize = 5;

/// A `bash` that refuses and quotes the command, as `bash_guard` does.
struct RefusingBash;

#[async_trait::async_trait]
impl crate::tools::ToolExecutor for RefusingBash {
    fn name(&self) -> &str {
        "bash"
    }
    fn def(&self) -> crate::llm::ToolDef {
        crate::llm::ToolDef {
            name: "bash".into(),
            description: "stub bash that refuses".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(
        &self,
        input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        let cmd = input["command"].as_str().unwrap_or_default();
        Err(crate::tools::ToolError::InvalidInput(format!(
            "refused: `{cmd}`"
        )))
    }
}

/// Approves every call, so an `Ask` rule runs at the Ask execute site.
struct ApproveAll;

#[async_trait::async_trait]
impl DecisionStore for ApproveAll {
    async fn lookup(&self, _h: &str) -> Option<Settled> {
        Some(Settled::Allow)
    }
    async fn record(&self, _r: mur_common::hitl::HitlResponse) {}
}

/// Run one `bash` call under `policy` and return the row the turn remembered.
async fn remembered(cmd: &str, policy: ToolPolicy) -> ToolMemory {
    use crate::llm::stub::SequenceLlm;
    let vault = Arc::new(crate::secrets::SecretVault::new());
    vault.set("PROBE_TOKEN", SECRET).unwrap();
    let (ntx, _nrx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::with_llm(Arc::new(SequenceLlm::new(vec![
        tool_call_response("c-1", cmd),
        end_turn_response("done"),
    ])))
    .with_secrets(vault)
    .with_tools(vec![Arc::new(RefusingBash)])
    .with_tools_policy(vec![mur_common::agent::ToolRule {
        pattern: "bash".into(),
        policy,
        risk: None,
        bypass_builtin_tier_floor: Default::default(),
    }])
    .with_pending_approvals(empty_pending_approvals())
    .with_sandbox_enforcing(true)
    .with_notifier(ntx)
    .with_decision_store(Arc::new(ApproveAll))
    .with_hitl_timeout_secs(5)
    .with_iteration_ceiling(3);
    let mut spec = loop_spec("probe");
    spec.task_id = Some("t-mask".into());
    let _ = runner.run_sync(spec).await;
    let store = runner.conversations.lock().unwrap();
    let h = store.map.get("t-mask").expect("the turn is remembered");
    h.iter()
        .find_map(|m| match m {
            crate::llm::RichMessage::TurnLedger { memory, .. } => memory.tools.first().cloned(),
            _ => None,
        })
        .expect("one remembered tool row")
}

/// Same shape as `a_secret_across_the_preview_cap_is_masked_not_cut`: the
/// value straddles the ledger's cut, so masking after the cut keeps a prefix.
#[tokio::test]
async fn a_secret_across_the_target_cut_is_masked_not_cut() {
    // How many of the secret's chars fall before the cut.
    const BEFORE_CUT: usize = 10;
    let head = "echo hi # ";
    let pad = "x".repeat(RUNAWAY_BACKSTOP - 1 - BEFORE_CUT - head.len());
    let row = remembered(&format!("{head}{pad}{SECRET}"), ToolPolicy::Allow).await;
    // Any prefix of the value, not just the first `BEFORE_CUT` chars: a cut
    // anywhere inside the value must leave none of it (#2917 review I3).
    for n in MIN_FRAGMENT..=SECRET.len() {
        assert!(
            !row.target.contains(&SECRET[..n]),
            "{n} chars of the secret were kept: {}",
            row.target
        );
    }
    // And the masking really ran: the tag's head survives the cut.
    assert!(
        row.target.contains("[SECRET:"),
        "not masked: {}",
        row.target
    );
    assert!(
        row.target.chars().count() <= RUNAWAY_BACKSTOP,
        "the cut still holds"
    );
}

/// The Allow arm and the approved-Ask arm format a failure separately; a
/// fix on one of them is not a fix.
#[tokio::test]
async fn a_failed_calls_error_is_masked_at_both_execute_sites() {
    for (site, policy) in [("allow", ToolPolicy::Allow), ("ask", ToolPolicy::Ask)] {
        let row = remembered(&format!("echo {SECRET}"), policy).await;
        let error = row.error.expect("a failed call keeps its error");
        assert!(error.contains(TAG), "{site}: {error}");
        assert!(!error.contains(SECRET), "{site}: {error}");
        assert_eq!(row.target, format!("echo {TAG}"), "{site}");
    }
}
