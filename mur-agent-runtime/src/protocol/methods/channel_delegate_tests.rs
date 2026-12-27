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

/// #3196: a delegate naming an agent's own log is refused before the model
/// runs, and its reply never lands in that log.
#[tokio::test]
async fn a_delegate_naming_an_agent_log_is_refused_and_writes_nothing() {
    use mur_common::agent::{HITL_CHANNEL_FILE, START_CHANNEL_FILE};
    for marker in [HITL_CHANNEL_FILE, START_CHANNEL_FILE] {
        let tmp = TempDir::new().unwrap();
        let svc = ChannelService::open(tmp.path()).unwrap();
        let ch = svc
            .create_for_agent("specialist", mur_channel::service::ChannelOwner::Legacy)
            .unwrap();
        let agent_home = tmp.path().join("agents").join("specialist");
        std::fs::create_dir_all(&agent_home).unwrap();
        std::fs::write(agent_home.join(marker), &ch.id).unwrap();
        let before = svc.load_events(&ch.id).unwrap().len();
        let calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let handler = ChannelDelegateHandler::new(
            Arc::new(TaskRunner::with_llm(Arc::new(NeverCalledLlm {
                calls: calls.clone(),
            }))),
            Arc::new(AgentIdentity::generate()),
            "specialist".into(),
            1,
            tmp.path().to_path_buf(),
        );
        let params = serde_json::json!({
            "channel_id": ch.id,
            "message": {"role": "user", "parts": [{"kind": "text", "text": "go"}]},
        });

        let out = handler.handle(Some(params), &RequestContext::none()).await;
        assert!(
            matches!(out, Err(HandlerError::ChannelNotConversation(_))),
            "{marker}: {out:?}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "{marker}: no model call"
        );
        assert_eq!(
            svc.load_events(&ch.id).unwrap().len(),
            before,
            "{marker}: nothing appended"
        );
    }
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

/// A `git init`ed repo with one commit, canonicalized: what a turn track
/// needs to open (`git worktree add`).
fn git_repo_at(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    let git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .current_dir(root)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
}

fn llm_reply(text: &str, bash: Option<&str>) -> crate::llm::LlmResponse {
    crate::llm::LlmResponse {
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        text: text.into(),
        input_tokens: 5,
        output_tokens: 5,
        model: "test".into(),
        tool_calls: bash
            .map(|cmd| crate::llm::ToolCallResult {
                call_id: "c1".into(),
                tool_name: "bash".into(),
                input: serde_json::json!({ "command": cmd }),
            })
            .into_iter()
            .collect(),
        stop_reason: if bash.is_some() {
            crate::llm::StopReason::ToolUse
        } else {
            crate::llm::StopReason::EndTurn
        },
        registry_key: None,
    }
}

fn delegate_handler(runner: TaskRunner, mur_home: &Path) -> ChannelDelegateHandler {
    ChannelDelegateHandler::new(
        Arc::new(runner),
        Arc::new(AgentIdentity::generate()),
        "specialist".into(),
        1,
        mur_home.to_path_buf(),
    )
}

fn delegate_params(task_id: &str, cwd: Option<&str>) -> Value {
    let mut p = serde_json::json!({
        "channel_id": "fleet-nope",
        "task_id": task_id,
        "message": {"role": "user", "parts": [{"kind": "text", "text": "go"}]},
    });
    if let Some(dir) = cwd {
        p["context"]["cwd"] = serde_json::json!(dir);
    }
    p
}

fn reply_text_from(task: &Value) -> String {
    task["messages"]
        .as_array()
        .and_then(|m| m.last())
        .and_then(|m| m["parts"].as_array())
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// #2572 as filed: "a delegated turn with a write-capable tool and an
/// entitled repository `cwd` opens a track". The shell's `pwd` is recorded
/// from inside the turn; it lands in the repo only through promote, and its
/// path says the shell ran in `.worktrees/turn-*`, not in the repo itself.
#[tokio::test]
async fn a_write_capable_delegated_turn_opens_a_track_in_the_callers_repo() {
    let tmp = TempDir::new().unwrap();
    let home = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let repo = home.join("repo");
    git_repo_at(&repo);
    let cwd = crate::tools::fs_policy::SessionCwd::new(home.clone());
    let bash: Arc<dyn crate::tools::ToolExecutor> =
        Arc::new(crate::tools::bash::BashTool::new(home.clone(), cwd.clone()));
    let llm = crate::llm::stub::SequenceLlm::new(vec![
        llm_reply("", Some("pwd > where.txt; printf b >> a.txt")),
        llm_reply("done", None),
    ]);
    let runner = TaskRunner::with_llm(Arc::new(llm))
        .with_tools(vec![bash])
        .with_tools_policy(vec![mur_common::agent::ToolRule {
            pattern: "bash".into(),
            policy: mur_common::agent::ToolPolicy::Allow,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }])
        .with_sandbox_enforcing(true)
        .with_pending_approvals(Arc::new(tokio::sync::Mutex::new(Default::default())))
        .with_notifier(tokio::sync::mpsc::channel(16).0)
        .with_session_cwd(cwd.clone(), vec![repo.to_string_lossy().into_owned()]);
    let handler = delegate_handler(runner, &home);

    let params = delegate_params("t-track", Some(&repo.to_string_lossy()));
    let out = handler
        .handle(Some(params), &RequestContext::none())
        .await
        .expect("the turn returns a Task");

    assert_eq!(out["state"], "completed", "{out}");
    let where_ = std::fs::read_to_string(repo.join("where.txt"))
        .unwrap_or_else(|e| panic!("where.txt promoted into the repo ({e}): {out}"));
    assert!(
        where_.contains("/.worktrees/turn-"),
        "the delegated shell ran in a turn track, not the repo: {where_}"
    );
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "a\nb");
    assert!(
        !home.join("where.txt").exists(),
        "nothing landed in the session dir"
    );
}

/// A directory the delegate must refuse: the turn stays in the session dir
/// and the reply names the refused path, same as any other refusal.
async fn assert_refused(requested: &str, home: &Path, roots: Vec<String>, why: &str) {
    let cwd = crate::tools::fs_policy::SessionCwd::new(home.to_path_buf());
    let runner = TaskRunner::new_stub_echo().with_session_cwd(cwd.clone(), roots);
    let handler = delegate_handler(runner, home);

    let out = handler
        .handle(
            Some(delegate_params("t-refused", Some(requested))),
            &RequestContext::none(),
        )
        .await
        .expect("a refused cwd still runs the turn");

    assert_eq!(
        cwd.for_turn("t-refused"),
        home,
        "{why}: the turn stays in the session dir"
    );
    let text = reply_text_from(&out);
    assert!(text.contains("[cwd]"), "{why}: the reply says so: {text}");
    assert!(text.contains(requested), "{why}: names {requested}: {text}");
}

/// A relative `context.cwd` would resolve against the runtime process's own
/// directory, which can be another entitled project. Built here so it
/// resolves to an entitled repo: without the check it is accepted.
#[cfg(unix)]
#[tokio::test]
async fn a_relative_cwd_is_refused_even_when_it_resolves_into_a_grant() {
    let tmp = TempDir::new().unwrap();
    let home = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let here = mur_track::turn::canonicalize(&std::env::current_dir().unwrap()).unwrap();
    let ups = here.components().count().saturating_sub(1);
    let relative = format!(
        "{}{}",
        "../".repeat(ups),
        repo.strip_prefix("/").unwrap().display()
    );
    assert_eq!(
        mur_track::turn::canonicalize(Path::new(&relative)).unwrap(),
        repo,
        "fixture: the relative path really points at the entitled repo"
    );

    assert_refused(
        &relative,
        &home,
        vec![repo.to_string_lossy().into_owned()],
        "relative",
    )
    .await;
}

#[tokio::test]
async fn a_cwd_that_is_a_file_is_refused() {
    let tmp = TempDir::new().unwrap();
    let home = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let file = repo.join("a.txt");
    std::fs::write(&file, "a\n").unwrap();

    assert_refused(
        &file.to_string_lossy(),
        &home,
        vec![repo.to_string_lossy().into_owned()],
        "file",
    )
    .await;
}

#[tokio::test]
async fn a_cwd_outside_the_grants_is_refused() {
    let tmp = TempDir::new().unwrap();
    let home = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let repo = home.join("repo");
    let outside = home.join("outside");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    assert_refused(
        &outside.to_string_lossy(),
        &home,
        vec![repo.to_string_lossy().into_owned()],
        "outside",
    )
    .await;
}

/// No `context.cwd` is not a refusal: the turn works in the session dir and
/// the reply carries no `[cwd]` note.
#[tokio::test]
async fn a_delegate_without_cwd_stays_in_the_session_dir() {
    let tmp = TempDir::new().unwrap();
    let home = mur_track::turn::canonicalize(tmp.path()).unwrap();
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let cwd = crate::tools::fs_policy::SessionCwd::new(home.clone());
    let runner = TaskRunner::new_stub_echo()
        .with_session_cwd(cwd.clone(), vec![repo.to_string_lossy().into_owned()]);
    let handler = delegate_handler(runner, &home);

    let out = handler
        .handle(
            Some(delegate_params("t-none", None)),
            &RequestContext::none(),
        )
        .await
        .unwrap();

    assert_eq!(cwd.for_turn("t-none"), home);
    let text = reply_text_from(&out);
    assert!(!text.contains("[cwd]"), "absent is not refused: {text}");
}

#[path = "channel_delegate_cwd_tests.rs"]
mod cwd_edges;
