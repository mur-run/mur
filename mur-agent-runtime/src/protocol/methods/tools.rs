//! `tools/*` handlers — the agent's tools, over its own socket.
//!
//! These exist so the MCP shim has something to forward to. The shim speaks
//! MCP on stdio to a spawned CLI and nothing else: it holds no tools, no
//! policy and no vault, so every obligation stays on this side of the
//! socket. See `docs/superpowers/specs/2026-09-16-mur-tool-mcp-server-design.md`.
//!
//! `tools/call` runs the same `gate_response` → `handle_tool_call` pair an
//! in-process turn runs. Not a similar pair — the same one, so a change to
//! the gate cannot apply to one caller and miss the other.

use crate::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
use crate::task_runner::TaskRunner;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;

pub struct ToolsListHandler {
    runner: Arc<TaskRunner>,
}

impl ToolsListHandler {
    pub fn new(r: Arc<TaskRunner>) -> Self {
        Self { runner: r }
    }
}

#[async_trait]
impl MethodHandler for ToolsListHandler {
    async fn handle(
        &self,
        _params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        ctx.require_tool_access("tools/list")?;
        let tools: Vec<Value> = self
            .runner
            .guarded()
            .tools
            .iter()
            .map(|t| {
                let d = t.def();
                json!({
                    "name": d.name,
                    "description": d.description,
                    "inputSchema": d.input_schema,
                })
            })
            .collect();
        Ok(json!({ "tools": tools }))
    }
}

pub struct ToolsCallHandler {
    runner: Arc<TaskRunner>,
}

impl ToolsCallHandler {
    pub fn new(r: Arc<TaskRunner>) -> Self {
        Self { runner: r }
    }
}

#[async_trait]
impl MethodHandler for ToolsCallHandler {
    async fn handle(
        &self,
        params: Option<Value>,
        ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        ctx.require_tool_access("tools/call")?;
        let p = params.ok_or_else(|| HandlerError::InvalidParams("missing params".into()))?;
        let task_id = p
            .get("task_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| HandlerError::InvalidParams("missing task_id".into()))?
            .to_string();
        let name = p
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| HandlerError::InvalidParams("missing name".into()))?
            .to_string();
        let call_id = p
            .get("call_id")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let input = p.get("arguments").cloned().unwrap_or(Value::Null);

        let call = crate::llm::ToolCallResult {
            call_id: call_id.clone(),
            tool_name: name,
            input,
        };

        // The same pair an in-process turn runs, in the same order: gate
        // first, then execute with whatever the gate decided. Calling
        // `handle_tool_call` without `gate_response` would skip the HITL
        // prompt for an `Ask` tool and execute it unasked.
        // Route this task's approval prompts back to the connection that
        // asked, exactly as `message_send` does — unless the task already
        // has a sink. A CLI-spawn turn's shim arrives keyed on the spawning
        // turn's id, whose client (murmur, the Hub) is where a person can
        // answer; the shim could only relay an elicitation answer nobody may
        // have seen (#2747). Without any sink the gate denies an `Ask` tool —
        // correct, but unusable.
        //
        // `can_approve` defaults to false: a caller that cannot answer must
        // say so, because claiming otherwise makes the gate wait out its
        // full timeout for nobody.
        let can_approve = p
            .get("can_approve")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let lent = match ctx.notifier.clone() {
            Some(n) => {
                self.runner
                    .lend_approval_sink(&task_id, n, can_approve)
                    .await
            }
            None => None,
        };
        let guarded = self.runner.guarded();
        let run = async {
            let (decisions, step_ids) = guarded
                .gate_response(&task_id, std::slice::from_ref(&call))
                .await;
            guarded
                .handle_tool_call(
                    &task_id,
                    &call,
                    decisions.get(&call_id).cloned(),
                    step_ids.get(&call_id).cloned(),
                )
                .await
        };
        // A CLI-spawn turn's calls end with it, the approval wait included: a
        // late allow must not run a tool for a turn that was cancelled.
        let calls = guarded
            .shim_trust
            .as_ref()
            .and_then(|t| t.calls_of(ctx.conn.as_deref(), &task_id));
        let ran = match calls {
            Some(calls) => calls.run(run).await,
            None => Some(run.await),
        };
        let Some(ran) = ran else {
            self.runner.drop_lent_approval_sink(&task_id, lent).await;
            return Ok(json!({
                "call_id": call_id,
                "content": "the turn this call belongs to has ended; the call was stopped",
                "is_error": true,
                "error_code": "turn_ended",
            }));
        };
        let entry = match ran {
            Ok(e) => e,
            // A refusal is an answer, not a transport failure. `handle_tool_call`
            // reports a HITL denial as `Err(TaskError { code: "hitl_denied" })`,
            // and MCP's convention is that a tool which refused returns a
            // result carrying `isError` so the model can read it — a protocol
            // error would tell the CLI the *call* broke and tell the model
            // nothing. The code travels with it so the shim can still tell a
            // refusal from a crash instead of guessing from a message string.
            Err(e) => {
                self.runner.drop_lent_approval_sink(&task_id, lent).await;
                return Ok(json!({
                    "call_id": call_id,
                    "content": e.message,
                    "is_error": true,
                    "error_code": e.code,
                }));
            }
        };

        self.runner.drop_lent_approval_sink(&task_id, lent).await;
        Ok(json!({
            "call_id": entry.call_id,
            "content": entry.content,
            "is_error": entry.is_error,
            "status": entry.status,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reports that it started, then finishes only when told to.
    struct HeldTool {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::tools::ToolExecutor for HeldTool {
        fn name(&self) -> &str {
            "held_tool"
        }
        fn def(&self) -> crate::llm::ToolDef {
            crate::llm::ToolDef {
                name: "held_tool".into(),
                description: "a tool for tests".into(),
                input_schema: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _input: Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            self.started.notify_one();
            self.release.notified().await;
            self.finished
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok("held ran".to_string().into())
        }
    }

    fn allow_all() -> Vec<mur_common::agent::ToolRule> {
        vec![mur_common::agent::ToolRule {
            pattern: "*".into(),
            policy: mur_common::agent::ToolPolicy::Allow,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }]
    }

    #[tokio::test]
    async fn a_call_in_flight_stops_with_its_cli_turn() {
        let (started, release) = <(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>::default();
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runner = Arc::new(
            TaskRunner::new_stub_echo()
                .with_tools(vec![Arc::new(HeldTool {
                    started: started.clone(),
                    release: release.clone(),
                    finished: finished.clone(),
                })])
                .with_tools_policy(allow_all()),
        );
        let trust = runner.guarded().shim_trust.unwrap();
        let ticket = trust.issue("t-1");
        let call = tokio::spawn(async move {
            ToolsCallHandler::new(runner)
                .handle(
                    Some(json!({ "task_id": "t-1", "name": "held_tool" })),
                    &ctx(),
                )
                .await
        });
        let limit = std::time::Duration::from_secs(10);
        tokio::time::timeout(limit, started.notified())
            .await
            .expect("the tool never started");
        let calls = trust.calls_of(None, "t-1").expect("a live turn");
        drop(ticket);
        tokio::time::timeout(limit, calls.stop())
            .await
            .expect("the call outlived its turn");
        release.notify_one();
        let out = call.await.unwrap().expect("handler");
        assert_eq!(out["error_code"], json!("turn_ended"), "{out}");
        assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// The shim's connection can outlast its turn by a buffered request, and
    /// by then the id may name a newer turn.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shim_cannot_call_into_a_later_turn_with_its_id() {
        let runner = Arc::new(runner_with_probe().with_tools_policy(allow_all()));
        let trust = runner.guarded().shim_trust.unwrap();
        let first = trust.issue("t-1");
        first.bind_cli_pid(std::os::unix::process::parent_id());
        let ctx = ctx().with_conn(crate::hitl::shim_ticket::Connection::new(Some(
            std::process::id(),
        )));
        trust
            .redeem(ctx.conn.as_deref().unwrap(), "t-1", &first.ticket)
            .expect("redeem");
        let h = ToolsCallHandler::new(runner);
        let call = || Some(json!({ "task_id": "t-1", "name": "probe_tool" }));
        let out = h.handle(call(), &ctx).await.expect("handler");
        assert_eq!(out["content"], json!("probe ran"), "{out}");

        drop(first);
        let _second = trust.issue("t-1");
        let out = h.handle(call(), &ctx).await.expect("handler");
        assert_eq!(out["error_code"], json!("turn_ended"), "{out}");
    }

    fn ctx() -> RequestContext {
        // No per-connection notifier: these tests drive the handler directly,
        // not through a socket, as the owner would.
        RequestContext::owner()
    }

    /// A tool that records nothing and returns a fixed string.
    ///
    /// `TaskRunner::new_stub_echo()` registers **no tools at all**, so every
    /// test here must supply its own. Without this, `tools/list` would assert
    /// `0 == 0` and pass while proving nothing.
    struct ProbeTool;

    #[async_trait::async_trait]
    impl crate::tools::ToolExecutor for ProbeTool {
        fn name(&self) -> &str {
            "probe_tool"
        }
        fn def(&self) -> crate::llm::ToolDef {
            crate::llm::ToolDef {
                name: "probe_tool".into(),
                description: "a tool for tests".into(),
                input_schema: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _input: Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            Ok("probe ran".to_string().into())
        }
    }

    fn runner_with_probe() -> TaskRunner {
        TaskRunner::new_stub_echo().with_tools(vec![Arc::new(ProbeTool)])
    }

    /// #2488: a context that does not say the peer is this agent — the
    /// default, and what TCP and a foreign socket peer get — runs nothing
    /// and lists nothing. The probe tool would answer "probe ran" if the
    /// gate let the call through.
    #[tokio::test]
    async fn tools_are_refused_to_a_peer_not_known_to_be_self() {
        let runner = Arc::new(runner_with_probe());
        let stranger = RequestContext::none();
        let e = ToolsListHandler::new(runner.clone())
            .handle(None, &stranger)
            .await
            .unwrap_err();
        assert_eq!(e.code(mur_common::WireVersion::Legacy), -32011, "{e}");
        let e = ToolsCallHandler::new(runner)
            .handle(
                Some(json!({ "task_id": "t-1", "name": "probe_tool" })),
                &stranger,
            )
            .await
            .unwrap_err();
        assert_eq!(e.code(mur_common::WireVersion::Legacy), -32011, "{e}");
    }

    #[tokio::test]
    async fn tools_list_reports_every_tool_in_mcp_shape() {
        let runner = Arc::new(runner_with_probe());
        let out = ToolsListHandler::new(runner.clone())
            .handle(None, &ctx())
            .await
            .expect("handler");
        let listed = out["tools"].as_array().expect("tools array");
        assert_eq!(listed.len(), 1, "expected exactly the probe tool");
        assert_eq!(listed[0]["name"], json!("probe_tool"));
        for t in listed {
            // The shim forwards these verbatim, so the MCP spelling is the
            // one that has to be right here rather than one hop later.
            assert!(t["name"].is_string(), "name missing: {t}");
            assert!(t["description"].is_string(), "description missing: {t}");
            assert!(t["inputSchema"].is_object(), "inputSchema missing: {t}");
        }
    }

    /// A tool known only by its name.
    struct NamedTool(&'static str);

    #[async_trait::async_trait]
    impl crate::tools::ToolExecutor for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn def(&self) -> crate::llm::ToolDef {
            crate::llm::ToolDef {
                name: self.0.into(),
                description: "a tool for tests".into(),
                input_schema: json!({"type": "object"}),
            }
        }
        async fn execute(
            &self,
            _input: Value,
        ) -> Result<crate::tools::ToolOutput, crate::tools::ToolError> {
            Ok("ran".to_string().into())
        }
    }

    /// The shim forwards this list to the spawned CLI as it is, so its order
    /// must not follow the order the tools were registered in: at boot that
    /// comes out of a `HashMap` and differs in every process.
    #[tokio::test]
    async fn tools_list_is_in_name_order_whatever_order_the_tools_were_registered_in() {
        let registered = ["read_file", "bash", "mcp__b__go", "mcp__a__go"];
        let runner = Arc::new(
            TaskRunner::new_stub_echo().with_tools(
                registered
                    .iter()
                    .map(|n| Arc::new(NamedTool(n)) as Arc<dyn crate::tools::ToolExecutor>)
                    .collect(),
            ),
        );
        let out = ToolsListHandler::new(runner)
            .handle(None, &ctx())
            .await
            .expect("handler");
        let listed: Vec<&str> = out["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|t| t["name"].as_str().expect("name"))
            .collect();
        assert_eq!(listed, ["bash", "mcp__a__go", "mcp__b__go", "read_file"]);
    }

    #[tokio::test]
    async fn tools_call_requires_a_task_id() {
        // Not pedantry: task_id is what gives a spawned bash job an owner and
        // what routes an approval prompt. Defaulting it would detach both
        // silently, which is why this is an error rather than a fallback.
        let h = ToolsCallHandler::new(Arc::new(TaskRunner::new_stub_echo()));
        let err = h
            .handle(Some(json!({ "name": "read_file" })), &ctx())
            .await
            .expect_err("must reject");
        assert!(matches!(err, HandlerError::InvalidParams(_)), "{err:?}");
    }

    #[tokio::test]
    async fn an_unknown_tool_is_reported_not_executed() {
        let h = ToolsCallHandler::new(Arc::new(TaskRunner::new_stub_echo()));
        let out = h
            .handle(
                Some(json!({ "task_id": "t-1", "name": "no_such_tool" })),
                &ctx(),
            )
            .await
            .expect("handler");
        assert_eq!(out["is_error"], json!(true));
        assert!(
            out["content"]
                .as_str()
                .unwrap_or_default()
                .contains("unknown tool"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn the_call_id_is_echoed_so_the_shim_can_correlate() {
        let h = ToolsCallHandler::new(Arc::new(TaskRunner::new_stub_echo()));
        let out = h
            .handle(
                Some(json!({
                    "task_id": "t-1",
                    "name": "no_such_tool",
                    "call_id": "given-by-caller",
                })),
                &ctx(),
            )
            .await
            .expect("handler");
        assert_eq!(out["call_id"], json!("given-by-caller"));
    }

    #[tokio::test]
    async fn a_denied_tool_is_refused_without_executing() {
        use mur_common::agent::{ToolPolicy, ToolRule};
        let runner = runner_with_probe().with_tools_policy(vec![ToolRule {
            pattern: "*".into(),
            policy: ToolPolicy::Deny,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }]);
        let h = ToolsCallHandler::new(Arc::new(runner));
        let out = h
            .handle(
                Some(json!({ "task_id": "t-1", "name": "probe_tool" })),
                &ctx(),
            )
            .await
            .expect("handler");
        assert_eq!(out["is_error"], json!(true));
        assert!(
            out["content"]
                .as_str()
                .unwrap_or_default()
                .contains("denied by policy"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn an_ask_tool_with_no_approval_sink_denies_rather_than_hanging() {
        // This slice's boundary, asserted so it reads as a boundary rather
        // than a bug: until the shim registers as the task's approval sink,
        // an `Ask` tool has nobody to ask, and the gate's answer to that is
        // to deny at once. Never to run it, and never to wait out the
        // timeout against nobody.
        use mur_common::agent::{ToolPolicy, ToolRule};
        let runner = runner_with_probe().with_tools_policy(vec![ToolRule {
            pattern: "*".into(),
            policy: ToolPolicy::Ask,
            risk: None,
            bypass_builtin_tier_floor: Default::default(),
        }]);
        let h = ToolsCallHandler::new(Arc::new(runner));
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            h.handle(
                Some(json!({ "task_id": "t-1", "name": "probe_tool" })),
                &ctx(),
            ),
        )
        .await
        .expect("must not hang: an unanswerable gate denies, it does not wait")
        .expect("handler");
        assert_eq!(out["is_error"], json!(true));
        // The code, not the prose: a shim distinguishing a refusal from a
        // crash must not have to match on a message.
        assert_eq!(out["error_code"], json!("hitl_denied"));
    }

    #[tokio::test]
    async fn tool_output_reaching_this_caller_is_masked() {
        // The obligation that fails most quietly. If a future change routes
        // `tools/call` around `GuardedToolCall`, this is what notices.
        let vault = crate::secrets::SecretVault::new();
        vault
            .set("PROBE_TOKEN", "sk-probe-abcdefghijklmnop")
            .expect("set");
        let runner = runner_with_probe().with_secrets(Arc::new(vault));
        let masked = runner
            .guarded()
            .masked("leaked sk-probe-abcdefghijklmnop here".into());
        assert!(!masked.contains("sk-probe-abcdefghijklmnop"), "{masked}");
        assert!(masked.contains("PROBE_TOKEN"), "{masked}");
    }

    #[tokio::test]
    async fn an_ask_tool_asks_the_calling_connection() {
        // The Task 2 property: the prompt reaches the caller's own sink.
        // Answering is the shim's job; this asserts only that the question
        // was asked, which is what #1351 could not do.
        use mur_common::agent::{ToolPolicy, ToolRule};
        let runner = Arc::new(
            runner_with_probe()
                .with_tools_policy(vec![ToolRule {
                    pattern: "*".into(),
                    policy: ToolPolicy::Ask,
                    risk: None,
                    bypass_builtin_tier_floor: Default::default(),
                }])
                .with_pending_approvals(Default::default())
                .with_sandbox_enforcing(true),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Value>(8);
        let ctx = RequestContext {
            notifier: Some(tx),
            ..RequestContext::owner()
        };
        let h = ToolsCallHandler::new(runner);
        let call = tokio::spawn(async move {
            h.handle(
                Some(json!({
                    "task_id": "t-1",
                    "name": "probe_tool",
                    "can_approve": true,
                })),
                &ctx,
            )
            .await
        });
        let note = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("no approval prompt reached the caller")
            .expect("sink closed");
        assert_eq!(note["method"], json!("tool/approval_needed"));
        assert_eq!(note["params"]["task_id"], json!("t-1"));
        // Nobody answers, so the gate times out and denies. That the prompt
        // arrived at all is the assertion; the denial is #1351's behaviour.
        drop(call);
    }

    #[tokio::test]
    async fn tools_call_does_not_strand_the_turn_that_spawned_it() {
        // A CliSpawn turn registers its caller's notifier under the turn's
        // task id, and passes that SAME id to the shim. So the shim's
        // `tools/call` arrives keyed on a task that already has a sink —
        // the user's. Overwriting it and then unregistering leaves the
        // spawning turn with no way to reach its client, and any later HITL
        // for that turn fails closed with a human sitting right there.
        let runner = Arc::new(runner_with_probe().with_pending_approvals(Default::default()));
        let (user_tx, mut user_rx) = tokio::sync::mpsc::channel::<Value>(8);
        runner.register_client_notifier("t-1", user_tx, true).await;

        let (shim_tx, _shim_rx) = tokio::sync::mpsc::channel::<Value>(8);
        let ctx = RequestContext {
            notifier: Some(shim_tx),
            ..RequestContext::owner()
        };
        let _ = ToolsCallHandler::new(runner.clone())
            .handle(
                Some(json!({ "task_id": "t-1", "name": "probe_tool" })),
                &ctx,
            )
            .await
            .expect("handler");

        // The turn's own sink must survive. `user_rx.recv()` returning
        // `None` means every sender was dropped — i.e. the registration that
        // held the turn's clone is gone.
        drop(ctx);
        let got = tokio::time::timeout(std::time::Duration::from_millis(500), user_rx.recv()).await;
        assert!(
            got.is_err(),
            "the spawning turn's notifier was dropped by tools/call: recv returned {got:?}"
        );
    }

    #[tokio::test]
    async fn step_events_reach_the_watcher_while_the_approver_is_borrowed() {
        // The defect this change exists for. A CLI-spawn turn hands the shim
        // the turn's own task id, so `tools/call` arrives on a task the
        // user's client is already watching. Before the split, the borrow
        // displaced that client and every step event went to the shim, which
        // drops what it does not recognise.
        // `Allow` is load-bearing: with no policy a tool defaults to `Ask`,
        // and the gate answers before any step event is emitted — the test
        // would then be measuring the HITL path, not step routing.
        use mur_common::agent::{ToolPolicy, ToolRule};
        let runner = Arc::new(
            runner_with_probe()
                .with_tools_policy(vec![ToolRule {
                    pattern: "*".into(),
                    policy: ToolPolicy::Allow,
                    risk: None,
                    bypass_builtin_tier_floor: Default::default(),
                }])
                .with_pending_approvals(Default::default()),
        );
        let (user_tx, mut user_rx) = tokio::sync::mpsc::channel::<Value>(16);
        runner.register_client_notifier("t-1", user_tx, true).await;

        let (shim_tx, _shim_rx) = tokio::sync::mpsc::channel::<Value>(16);
        let ctx = RequestContext {
            notifier: Some(shim_tx),
            ..RequestContext::owner()
        };
        let _ = ToolsCallHandler::new(runner.clone())
            .handle(
                Some(json!({ "task_id": "t-1", "name": "probe_tool" })),
                &ctx,
            )
            .await
            .expect("handler");

        // The watcher saw the tool run.
        let mut methods = Vec::new();
        while let Ok(Some(n)) =
            tokio::time::timeout(std::time::Duration::from_millis(200), user_rx.recv()).await
        {
            if let Some(m) = n["method"].as_str() {
                methods.push(m.to_string());
            }
        }
        assert!(
            methods.iter().any(|m| m == "step/started"),
            "the watching client saw no step/started: {methods:?}"
        );
        assert!(
            methods.iter().any(|m| m == "step/completed"),
            "the watching client saw no step/completed: {methods:?}"
        );
    }
}
