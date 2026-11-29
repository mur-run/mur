use super::*;
use tempfile::TempDir;

struct NeverRunsTool {
    ran: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl crate::tools::ToolExecutor for NeverRunsTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn def(&self) -> crate::llm::ToolDef {
        crate::llm::ToolDef {
            name: "bash".into(),
            description: "test tool".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        self.ran.store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(crate::tools::ToolOutput {
            text: "ran".into(),
            status: crate::tools::ToolStatus::Ok,
            images: Vec::new(),
        })
    }
}

/// The wiring, not the flag: `channel/delegate` must MARK its turn
/// unattended, not merely be capable of it.
///
/// The signal is time. The runner below has an agent-wide notifier and a
/// 600 s approval timeout, so an unmarked turn parks on that notifier for
/// ten minutes — which is the bug as users met it: a delegated step that
/// returns empty with nothing naming approval. Marked, the gate answers
/// before a prompt is ever built, so the whole call finishes inside the
/// two-second budget here.
#[tokio::test]
async fn a_delegated_turn_marks_itself_unattended() {
    let tmp = TempDir::new().unwrap();
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tool_call = crate::llm::LlmResponse {
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        text: String::new(),
        input_tokens: 1,
        output_tokens: 1,
        model: "test".into(),
        tool_calls: vec![crate::llm::ToolCallResult {
            call_id: "c-1".into(),
            tool_name: "bash".into(),
            input: serde_json::json!({"command": "echo hi"}),
        }],
        stop_reason: crate::llm::StopReason::ToolUse,
        registry_key: None,
    };
    let done = crate::llm::LlmResponse {
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        text: "DONE".into(),
        input_tokens: 1,
        output_tokens: 1,
        model: "test".into(),
        tool_calls: vec![],
        stop_reason: crate::llm::StopReason::EndTurn,
        registry_key: None,
    };
    // A notifier nobody reads: exactly the shape that turned the missing
    // mark into a ten-minute wait instead of an immediate refusal.
    let (ntx, _nrx) = tokio::sync::mpsc::channel(8);
    let runner = Arc::new(
        TaskRunner::with_llm(Arc::new(crate::llm::stub::SequenceLlm::new(vec![
            tool_call, done,
        ])))
        .with_tools(vec![Arc::new(NeverRunsTool { ran: ran.clone() })])
        .with_tools_policy(vec![mur_common::agent::ToolRule {
            pattern: "bash".into(),
            policy: mur_common::agent::ToolPolicy::Ask,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }])
        .with_pending_approvals(Arc::new(tokio::sync::Mutex::new(
            std::collections::HashMap::new(),
        )))
        .with_notifier(ntx)
        .with_hitl_timeout_secs(600),
    );
    let handler = ChannelDelegateHandler::new(
        runner,
        Arc::new(AgentIdentity::generate()),
        "specialist".into(),
        1,
        tmp.path().to_path_buf(),
    );
    let params = serde_json::json!({
        "channel_id": "fleet-nope",
        "message": {"role": "user", "parts": [{"kind": "text", "text": "go"}]},
    });

    let out = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        handler.handle(Some(params), &RequestContext::none()),
    )
    .await
    .expect("must not park on an approval nobody can answer");
    assert!(out.is_ok(), "the turn still returns a Task: {out:?}");
    assert!(
        !ran.load(std::sync::atomic::Ordering::Relaxed),
        "the gated tool must not execute"
    );
}

/// The handler, not the parser: a delegate dialed with `context.cwd` must
/// run its turn in that repo. Without this the turn stayed in the agent's
/// session dir and opened no turn track, so parallel delegates shared one
/// working tree — and the parse-only and params-only tests stayed green.
#[tokio::test]
async fn a_delegated_turn_runs_in_the_callers_cwd() {
    let tmp = TempDir::new().unwrap();
    let root = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let cwd = crate::tools::fs_policy::SessionCwd::new(root.clone());
    let runner = Arc::new(
        TaskRunner::new_stub_echo()
            .with_session_cwd(cwd.clone(), vec![repo.to_string_lossy().into_owned()]),
    );
    let handler = ChannelDelegateHandler::new(
        runner,
        Arc::new(AgentIdentity::generate()),
        "specialist".into(),
        1,
        tmp.path().to_path_buf(),
    );
    let params = serde_json::json!({
        "channel_id": "fleet-nope",
        "task_id": "t-cwd",
        "context": {"cwd": repo.to_string_lossy()},
        "message": {"role": "user", "parts": [{"kind": "text", "text": "go"}]},
    });

    let out = handler.handle(Some(params), &RequestContext::none()).await;
    assert!(out.is_ok(), "the turn returns a Task: {out:?}");
    assert_eq!(
        cwd.for_turn("t-cwd"),
        repo,
        "the delegated turn works in the caller's repo, not the session dir"
    );
}

struct SlowOkTool;

#[async_trait::async_trait]
impl crate::tools::ToolExecutor for SlowOkTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn def(&self) -> crate::llm::ToolDef {
        crate::llm::ToolDef {
            name: "bash".into(),
            description: "slow test tool".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
    ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        Ok(crate::tools::ToolOutput {
            text: "ran".into(),
            status: crate::tools::ToolStatus::Ok,
            images: Vec::new(),
        })
    }
}

/// The delegate beats on the connection that dialed it: a router waiting
/// on a slow specialist sees a `turn/heartbeat` frame carrying the task id
/// before the reply — the frame the 90 s idle timeout is counting on.
#[tokio::test]
async fn a_delegated_turn_beats_on_the_callers_connection() {
    let tmp = TempDir::new().unwrap();
    let tool_call = crate::llm::LlmResponse {
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        text: String::new(),
        input_tokens: 1,
        output_tokens: 1,
        model: "test".into(),
        tool_calls: vec![crate::llm::ToolCallResult {
            call_id: "c-1".into(),
            tool_name: "bash".into(),
            input: serde_json::json!({"command": "sleep"}),
        }],
        stop_reason: crate::llm::StopReason::ToolUse,
        registry_key: None,
    };
    let done = crate::llm::LlmResponse {
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        text: "DONE".into(),
        input_tokens: 1,
        output_tokens: 1,
        model: "test".into(),
        tool_calls: vec![],
        stop_reason: crate::llm::StopReason::EndTurn,
        registry_key: None,
    };
    let runner = Arc::new(
        TaskRunner::with_llm(Arc::new(crate::llm::stub::SequenceLlm::new(vec![
            tool_call, done,
        ])))
        .with_tools(vec![Arc::new(SlowOkTool)])
        .with_tools_policy(vec![mur_common::agent::ToolRule {
            pattern: "bash".into(),
            policy: mur_common::agent::ToolPolicy::Allow,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }])
        .with_pending_approvals(Arc::new(tokio::sync::Mutex::new(
            std::collections::HashMap::new(),
        )))
        .with_hitl_timeout_secs(1),
    );
    let handler = ChannelDelegateHandler::new(
        runner,
        Arc::new(AgentIdentity::generate()),
        "specialist".into(),
        1,
        tmp.path().to_path_buf(),
    )
    .with_heartbeat_interval(std::time::Duration::from_millis(50));
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let params = serde_json::json!({
        "channel_id": "fleet-nope",
        "task_id": "t-beat",
        "message": {"role": "user", "parts": [{"kind": "text", "text": "go"}]},
    });
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        handler.handle(Some(params), &RequestContext::with_notifier(tx)),
    )
    .await
    .expect("turn finishes");
    assert!(out.is_ok(), "{out:?}");
    let mut beats = 0;
    while let Ok(f) = rx.try_recv() {
        if f["method"] == crate::protocol::heartbeat::HEARTBEAT_METHOD {
            assert_eq!(f["params"]["task_id"], "t-beat");
            beats += 1;
        }
    }
    assert!(
        beats >= 1,
        "a 400 ms tool at a 50 ms beat must produce at least one frame"
    );
}

struct NeverCalledLlm {
    calls: Arc<std::sync::atomic::AtomicU64>,
}

#[async_trait::async_trait]
impl crate::llm::LlmClient for NeverCalledLlm {
    async fn generate(
        &self,
        _req: crate::llm::LlmRequest,
    ) -> Result<crate::llm::LlmResponse, crate::llm::LlmError> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(crate::llm::LlmResponse {
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            text: "should not run".into(),
            input_tokens: 1,
            output_tokens: 1,
            model: "never".into(),
            tool_calls: vec![],
            stop_reason: crate::llm::StopReason::EndTurn,
            registry_key: None,
        })
    }
    fn model_name(&self) -> &str {
        "never"
    }
}

/// §3.8 / §7: a coding brief on an agent whose policy denies write_file
/// fails before the first LLM call, naming the tool and the grant.
#[tokio::test]
async fn a_delegate_missing_a_declared_need_fails_before_the_model_is_called() {
    let tmp = TempDir::new().unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let runner = Arc::new(
        TaskRunner::with_llm(Arc::new(NeverCalledLlm {
            calls: calls.clone(),
        }))
        .with_tools(vec![Arc::new(NeverRunsTool {
            ran: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })])
        .with_tools_policy(vec![mur_common::agent::ToolRule {
            pattern: "bash".into(),
            policy: mur_common::agent::ToolPolicy::Deny,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }])
        .with_pending_approvals(Arc::new(tokio::sync::Mutex::new(
            std::collections::HashMap::new(),
        )))
        .with_hitl_timeout_secs(1),
    );
    let handler = ChannelDelegateHandler::new(
        runner,
        Arc::new(AgentIdentity::generate()),
        "specialist".into(),
        1,
        tmp.path().to_path_buf(),
    );
    // `bash` is registered but denied; `write_file` is not registered at all.
    let params = serde_json::json!({
        "channel_id": "fleet-nope",
        "task_id": "t-pre",
        "needs": ["write_file", "bash"],
        "message": {"role": "user", "parts": [{"kind": "text", "text": "edit src/lib.rs"}]},
    });
    let out = handler
        .handle(Some(params), &RequestContext::none())
        .await
        .expect("a Task, not an RPC error");
    assert_eq!(out["state"], "failed", "{out}");
    assert_eq!(out["error"]["code"], "cannot_start", "{out}");
    assert_eq!(
        out["error"]["message"],
        "cannot start: specialist has no write_file — mur agent perm tool-allow specialist write_file",
        "{out}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "no model call"
    );
}

#[test]
fn append_self_reply_is_signed_by_the_specialist() {
    let tmp = TempDir::new().unwrap();
    let id = AgentIdentity::generate();
    let svc = ChannelService::open(tmp.path()).unwrap();
    let ch = svc
        .create_for_agent("qa", mur_channel::service::ChannelOwner::Legacy)
        .unwrap();
    append_self_reply(tmp.path(), &ch.id, "qa", &id, 0, "the answer", "t-1", None).unwrap();
    let evs = svc.load_events(&ch.id).unwrap();
    let reply = evs
        .iter()
        .rev()
        .find(|e| {
            e.kind == EventKind::Message
                && matches!(&e.actor, ChannelActor::Agent { id } if id == "qa")
        })
        .unwrap();
    assert_eq!(reply.payload["text"], "the answer");
    assert!(mur_channel::sign::verify_one(
        &ch.id,
        reply,
        &id.verifying_key_bytes(),
        true
    ));
}

fn write_fleet(home: &Path, name: &str, members: &[&str], router: Option<&str>) {
    write_fleet_with_team(home, name, members, router, None);
}

fn write_fleet_with_team(
    home: &Path,
    name: &str,
    members: &[&str],
    router: Option<&str>,
    team_id: Option<&str>,
) {
    let dir = home.join("fleets").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut yaml = format!("name: {name}\nchannel_id: fleet-{name}\nmembers:\n");
    for m in members {
        yaml.push_str(&format!("  - {m}\n"));
    }
    if let Some(r) = router {
        yaml.push_str(&format!("router: {r}\n"));
    }
    if let Some(t) = team_id {
        yaml.push_str(&format!("team_id: {t}\n"));
    }
    std::fs::write(dir.join("fleet.yaml"), yaml).unwrap();
}

#[test]
fn verified_active_fleet_requires_membership() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    write_fleet(home, "dev", &["qa", "pm"], None);

    // member → Some
    assert_eq!(
        verified_active_fleet(home, "qa", "fleet-dev").as_deref(),
        Some("dev")
    );
    // non-member → None (confused-deputy defense): a crafted channel id for a
    // real fleet must not surface that fleet's skills to a non-member.
    assert_eq!(verified_active_fleet(home, "eve", "fleet-dev"), None);
    // non-fleet / malformed channel id → None
    assert_eq!(verified_active_fleet(home, "qa", "agent:foo:uuid"), None);
    assert_eq!(verified_active_fleet(home, "qa", "fleet-../etc"), None);
    // fleet not on disk → None (fail-closed)
    assert_eq!(verified_active_fleet(home, "qa", "fleet-ghost"), None);
}

#[test]
fn verified_active_fleet_accepts_router() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    // explicit router that is not in the members list
    write_fleet(home, "ops", &["qa"], Some("lead"));
    assert_eq!(
        verified_active_fleet(home, "lead", "fleet-ops").as_deref(),
        Some("ops")
    );
    // default router (concierge "mur") when none is set
    write_fleet(home, "sq", &["qa"], None);
    assert_eq!(
        verified_active_fleet(home, "mur", "fleet-sq").as_deref(),
        Some("sq")
    );
}

#[test]
fn verified_active_team_reads_fleet_team_id() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // fleet with a team_id → returns it
    write_fleet_with_team(home, "alpha", &["qa"], None, Some("org-x"));
    assert_eq!(
        verified_active_team(home, "fleet-alpha").as_deref(),
        Some("org-x")
    );

    // fleet without team_id → None
    write_fleet_with_team(home, "beta", &["qa"], None, None);
    assert_eq!(verified_active_team(home, "fleet-beta"), None);

    // non-fleet channel → None
    assert_eq!(verified_active_team(home, "agent:foo:uuid"), None);

    // fleet not on disk → None (fail-closed)
    assert_eq!(verified_active_team(home, "fleet-ghost"), None);
}
