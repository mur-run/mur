//! The PR-1 form of the spec §4 merge gate: a layer-3-raised call, a
//! hook-asked call, an explicit user `ask` rule and a call after a human deny
//! all still reach the human. In PR-1 "reach the human" means the call's
//! `tool/approval_needed` entry carries no `reviewer_eligible`. PR-2 adds the
//! auto-allowing reviewer to the same cases.

use super::*;
use crate::hitl::batch::{
    REVIEWER_ELIGIBLE_FIELD, REVIEWER_INELIGIBLE_FIELD, TRACK_ROOT_FIELD, TURN_CWD_FIELD,
};
use crate::hooks::{Decision, HookChain, HookCtx, HookError};
use mur_common::agent::{ToolPolicy, ToolRule};
use mur_common::hitl::surface::CLI_SURFACE;
use std::time::Duration;

pub(super) const INSIDE: &str = "rm -rf build/out";
const OUTSIDE: &str = "rm -rf ../x";

fn git_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let td = tempfile::tempdir().unwrap();
    let root = mur_track::turn::canonicalize(td.path()).unwrap();
    let git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .current_dir(&root)
            .status()
            .unwrap();
        assert!(st.success());
    };
    git(&["init", "-q"]);
    std::fs::create_dir_all(root.join("build/out")).unwrap();
    std::fs::write(root.join("build/out/a.o"), "obj").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
    (td, root)
}

pub(super) struct Wire {
    _td: tempfile::TempDir,
    pub(super) runner: TaskRunner,
    pub(super) pa: HitlApprovals,
    pub(super) rx: tokio::sync::mpsc::Receiver<serde_json::Value>,
}

fn rule(policy: ToolPolicy) -> ToolRule {
    ToolRule {
        pattern: "bash".into(),
        policy,
        risk: None,
        bypass_builtin_tier_floor: Default::default(),
    }
}

/// `bash: allow`: `rm -rf` asks only through the builtin `Destructive`
/// floor, so no user rule asked for a human.
pub(super) fn wire(policy: ToolPolicy, edit: impl FnOnce(TaskRunner) -> TaskRunner) -> Wire {
    let (td, project) = git_repo();
    let pa = empty_pending_approvals();
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let runner = TaskRunner::new_stub_echo()
        .with_tools(vec![Arc::new(CountingBashTool::default())])
        .with_tools_policy(vec![rule(policy)])
        .with_sandbox_enforcing(true)
        .with_pending_approvals(pa.clone())
        .with_notifier(tx)
        .with_hitl_timeout_secs(5)
        .with_session_cwd(
            crate::tools::fs_policy::SessionCwd::new(project.clone()),
            vec![project.to_string_lossy().into_owned()],
        );
    Wire {
        _td: td,
        runner: edit(runner),
        pa,
        rx,
    }
}

pub(super) fn bash(id: &str, cmd: &str) -> crate::llm::ToolCallResult {
    crate::llm::ToolCallResult {
        call_id: id.into(),
        tool_name: "bash".into(),
        input: serde_json::json!({ "command": cmd }),
    }
}

impl Wire {
    /// Start turn `id` the way `run_sync` does: inherit the ledger, open the track.
    pub(super) async fn begin(&self, id: &str, parent: Option<&str>, track: bool) {
        self.runner.denial_ledger.begin_turn(id, parent, None);
        if track {
            self.runner.begin_turn_track(id).await;
            assert!(
                self.runner.track_roots.lock().unwrap().contains_key(id),
                "test setup: turn {id} must have a track"
            );
        }
    }

    /// Gate `calls` in turn `id`, a human answering every ask `allow` on the
    /// CLI; returns the `calls` array of the one `tool/approval_needed`.
    async fn ask(
        &mut self,
        id: &str,
        calls: &[crate::llm::ToolCallResult],
        allow: bool,
    ) -> Vec<serde_json::Value> {
        let pa = self.pa.clone();
        let human = tokio::spawn(async move {
            for _ in 0..500 {
                let senders: Vec<_> = {
                    let mut g = pa.lock().await;
                    let keys: Vec<String> = g.keys().cloned().collect();
                    keys.into_iter().filter_map(|k| g.remove(&k)).collect()
                };
                if !senders.is_empty() {
                    for tx in senders {
                        let _ = tx.send(crate::hitl::HitlDecision {
                            release: None,
                            allow,
                            reason: None,
                            surface: Some(CLI_SURFACE.into()),
                            awaiting_human: false,
                            refusal_code: None,
                        });
                    }
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let (out, _) = self.runner.gate_response(id, calls).await;
        human.abort();
        for c in calls {
            assert_eq!(
                out.get(&c.call_id).map(|d| d.allow),
                Some(allow),
                "{id}/{}: the human's answer stands",
                c.call_id
            );
        }
        let n = self.rx.try_recv().expect("one tool/approval_needed");
        assert_eq!(n["method"], "tool/approval_needed");
        n["params"]["calls"].as_array().cloned().unwrap()
    }
}

fn eligible(entry: &serde_json::Value) -> bool {
    match entry.get(REVIEWER_ELIGIBLE_FIELD) {
        None => false,
        Some(v) => {
            assert_eq!(v, &serde_json::json!(true), "the field is only ever `true`");
            true
        }
    }
}

/// The reason code an in-scope, excluded call carries (shadow-skip §6.1).
fn ineligible(entry: &serde_json::Value) -> Option<&str> {
    entry
        .get(REVIEWER_INELIGIBLE_FIELD)
        .and_then(|v| v.as_str())
}

#[tokio::test]
async fn an_rm_inside_the_track_is_marked_and_registered() {
    let registry = Arc::new(crate::hitl::reviewer_registry::ReviewerRegistry::default());
    let mut w = wire(ToolPolicy::Allow, |r| {
        r.with_reviewer_registry(registry.clone())
    });
    w.begin("t1", None, true).await;
    let calls = w.ask("t1", &[bash("c1", INSIDE)], true).await;
    assert!(eligible(&calls[0]), "{:?}", calls[0]);
    let hitl_id = calls[0]["hitl_id"].as_str().unwrap();
    let (hash, call) = registry
        .take_eligible(hitl_id)
        .expect("registered by hitl_id");
    assert_eq!(hash, calls[0]["action_hash"].as_str().unwrap());
    assert_eq!(call.paths.len(), 1);
    assert!(call.paths[0].ends_with("build/out"), "{:?}", call.paths);
    assert_eq!(
        call.bytes,
        Some(3),
        "sized from the track's copy of build/out"
    );
}

/// Case 6: eligibility is per call — a batch mate outside the track is not
/// marked, and does not unmark the one inside.
#[tokio::test]
async fn a_batch_mate_outside_the_track_is_not_marked() {
    let mut w = wire(ToolPolicy::Allow, |r| r);
    w.begin("t1", None, true).await;
    let calls = w
        .ask("t1", &[bash("c1", INSIDE), bash("c2", OUTSIDE)], true)
        .await;
    assert!(eligible(&calls[0]));
    assert!(!eligible(&calls[1]), "{:?}", calls[1]);
    assert_eq!(ineligible(&calls[0]), None);
    assert_eq!(ineligible(&calls[1]), Some("outside_track"));
}

/// Shadow-skip spec §10: a compound `rm` is named, and registered so the
/// TUI can record it; an out-of-scope call carries neither field.
#[tokio::test]
async fn a_compound_rm_carries_its_reason_and_a_read_carries_nothing() {
    let registry = Arc::new(crate::hitl::reviewer_registry::ReviewerRegistry::default());
    let mut w = wire(ToolPolicy::Ask, |r| {
        r.with_reviewer_registry(registry.clone())
    });
    w.begin("t1", None, true).await;
    let calls = w
        .ask(
            "t1",
            &[bash("c1", "rm probe.tmp && git status"), bash("c2", "ls")],
            true,
        )
        .await;
    // `bash: ask` puts the explicit rule first, ahead of the parse.
    assert_eq!(ineligible(&calls[0]), Some("explicit_ask_rule"));
    let id = calls[0]["hitl_id"].as_str().unwrap();
    assert_eq!(
        registry.peek(id),
        crate::hitl::reviewer_registry::Peek::NotEligible
    );
    assert!(
        !eligible(&calls[1]) && ineligible(&calls[1]).is_none(),
        "{:?}",
        calls[1]
    );

    // Rule 3 rev 4 accepts `&& echo done`; `git` is still outside the
    // allowlist, and the registry keeps which head stopped the parse.
    let registry = Arc::new(crate::hitl::reviewer_registry::ReviewerRegistry::default());
    let mut w = wire(ToolPolicy::Allow, |r| {
        r.with_reviewer_registry(registry.clone())
    });
    w.begin("t2", None, true).await;
    let calls = w
        .ask("t2", &[bash("c3", "rm probe.tmp && git status")], true)
        .await;
    assert_eq!(ineligible(&calls[0]), Some("unparsed_command"));
    let id = calls[0]["hitl_id"].as_str().unwrap();
    let (_, reg) = registry.take_any(id).expect("registered");
    assert_eq!(
        reg,
        crate::hitl::reviewer_registry::Registered::NotEligible(
            mur_common::hitl::reviewer::IneligibleReason::UnparsedCommand,
            Some("segment_head:git".into()),
        )
    );
}

/// Case 5: no open track, no eligibility.
#[tokio::test]
async fn without_a_track_nothing_is_marked() {
    let mut w = wire(ToolPolicy::Allow, |r| r);
    w.begin("t1", None, false).await;
    let calls = w.ask("t1", &[bash("c1", INSIDE)], true).await;
    assert!(!eligible(&calls[0]));
    assert_eq!(ineligible(&calls[0]), Some("no_track"));
}

/// The user's own `bash: ask` is a rule requiring a prompt (spec §4).
#[tokio::test]
async fn an_explicit_ask_rule_is_not_marked() {
    let mut w = wire(ToolPolicy::Ask, |r| r);
    w.begin("t1", None, true).await;
    let calls = w.ask("t1", &[bash("c1", INSIDE)], true).await;
    assert!(!eligible(&calls[0]));
}

/// Case 3: a `pre_tool_use` hook asked.
#[tokio::test]
async fn a_hook_ask_is_not_marked() {
    struct Asks;
    #[async_trait::async_trait]
    impl crate::hooks::Hook for Asks {
        fn name(&self) -> &str {
            "Asks"
        }
        async fn pre_tool_use(
            &self,
            _ctx: &HookCtx,
            _call: &crate::hooks::ToolCall,
            _tok: &CancellationToken,
        ) -> Result<Decision, HookError> {
            Ok(Decision::AskUser {
                prompt: "ok?".into(),
                default: crate::hooks::AskDefault::Deny,
                scope_key: mur_common::permissions::ScopeKey {
                    agent_id: "a".into(),
                    tool_name: "bash".into(),
                    input_schema_hash: String::new(),
                },
                one_shot: false,
            })
        }
    }
    let mut w = wire(ToolPolicy::Allow, |r| {
        r.with_hook_chain(
            Arc::new(HookChain::new(vec![Arc::new(Asks)])),
            HookCtx::for_test_with_turn_flags(Vec::new()),
            CancellationToken::new(),
        )
    });
    w.begin("t1", None, true).await;
    let calls = w.ask("t1", &[bash("c1", INSIDE)], true).await;
    assert!(!eligible(&calls[0]));
}

/// Case 2: a call layer 3 raised is not marked. Layer 3 only rates the
/// `Write` band, so the raised call is one `Write` became `Destructive`.
#[tokio::test]
async fn an_intent_raised_call_is_not_marked() {
    use crate::hitl::intent::{IntentChecker, tests::Fixed};
    let mut w = wire(ToolPolicy::Allow, |r| {
        r.with_intent_checker(Arc::new(IntentChecker::new(
            Arc::new(Fixed(Ok("destructive"), Duration::ZERO)),
            Duration::from_secs(1),
        )))
    });
    w.begin("t1", None, true).await;
    let calls = w.ask("t1", &[bash("c1", "python3 clean.py")], true).await;
    assert!(!eligible(&calls[0]), "{:?}", calls[0]);
    assert_eq!(
        ineligible(&calls[0]),
        None,
        "statically `Write`: out of scope"
    );
}

/// Case 4: a human deny holds the reviewer off the rest of the conversation
/// until the human approves something; another conversation is untouched.
#[tokio::test]
async fn a_human_deny_holds_until_a_human_approves() {
    let mut w = wire(ToolPolicy::Allow, |r| r);
    w.begin("t1", None, true).await;
    let calls = w.ask("t1", &[bash("c1", INSIDE)], false).await;
    assert!(eligible(&calls[0]), "eligible before any deny");

    w.begin("t2", Some("t1"), true).await;
    let calls = w.ask("t2", &[bash("c2", INSIDE)], true).await;
    assert!(!eligible(&calls[0]), "held after the deny");

    w.begin("x1", None, true).await;
    let calls = w.ask("x1", &[bash("c3", INSIDE)], true).await;
    assert!(eligible(&calls[0]), "another conversation is not held");

    w.begin("t3", Some("t2"), true).await;
    let calls = w.ask("t3", &[bash("c4", INSIDE)], true).await;
    assert!(
        eligible(&calls[0]),
        "released by the human's approval in t2"
    );
}

/// Nobody answered in time, which is neither a no nor a yes from a person. An
/// unanswered ask parks first, so the parked wait is what has to run out.
#[tokio::test]
async fn a_timeout_neither_holds_nor_releases() {
    for held in [false, true] {
        let mut w = wire(ToolPolicy::Allow, |r| r.with_hitl_timeout_secs(1));
        w.runner.parking.set_park_max(Duration::from_millis(300));
        w.begin("t1", None, true).await;
        if held {
            w.runner.denial_ledger.hold_reviewer("t1");
        }
        let calls = [bash("c1", INSIDE)];
        let gate = w.runner.gate_response("t1", &calls);
        let ended = tokio::time::timeout(Duration::from_secs(10), gate).await;
        let (out, _) = ended.expect("the wait runs out");
        assert!(w.rx.try_recv().is_ok(), "the human was asked");
        assert!(
            crate::hitl::batch::is_timeout(&out["c1"]),
            "{:?}",
            out["c1"]
        );
        assert_eq!(w.runner.denial_ledger.reviewer_held("t1"), held);
    }
}

/// Every call was allowed before the stop, so the stop refuses nothing and the
/// approval still ends the hold.
#[tokio::test]
async fn a_stop_after_the_last_yes_does_not_hold() {
    let mut w = wire(ToolPolicy::Allow, |r| r);
    w.begin("t1", None, true).await;
    w.runner.denial_ledger.hold_reviewer("t1");
    let calls = [bash("c1", INSIDE)];
    {
        let gate = w.runner.gate_response("t1", &calls);
        tokio::pin!(gate);
        let asked = tokio::select! {
            _ = &mut gate => panic!("the gate ended before it was stopped"),
            n = w.rx.recv() => n.expect("asked"),
        };
        let id = asked["params"]["calls"][0]["hitl_id"].as_str().unwrap();
        let waiting = w.pa.lock().await.remove(id).expect("still waiting");
        let yes = crate::hitl::HitlDecision {
            release: None,
            allow: true,
            reason: None,
            surface: Some(CLI_SURFACE.into()),
            awaiting_human: false,
            refusal_code: None,
        };
        waiting.send(yes).expect("the gate still listens");
    }
    assert!(!w.runner.denial_ledger.reviewer_held("t1"));
}

/// PR-2 Task 2: an eligible entry carries the canonical root the runtime
/// checked it against (`TrackRoots`); an ineligible batch mate carries none.
#[tokio::test]
async fn an_eligible_call_carries_the_track_root_and_nothing_else_does() {
    let registry = Arc::new(crate::hitl::reviewer_registry::ReviewerRegistry::default());
    let mut w = wire(ToolPolicy::Allow, |r| {
        r.with_reviewer_registry(registry.clone())
    });
    w.begin("t1", None, true).await;
    let root = w
        .runner
        .track_roots
        .lock()
        .unwrap()
        .get("t1")
        .cloned()
        .expect("the turn published its root");
    let calls = w
        .ask("t1", &[bash("c1", INSIDE), bash("c2", OUTSIDE)], true)
        .await;
    assert!(eligible(&calls[0]));
    assert_eq!(
        calls[0][TRACK_ROOT_FIELD],
        serde_json::json!(root),
        "{:?}",
        calls[0]
    );
    assert_eq!(
        mur_track::turn::canonicalize(&root).unwrap(),
        root,
        "canonical"
    );
    assert!(calls[1].get(TRACK_ROOT_FIELD).is_none(), "{:?}", calls[1]);
    // The turn runs in the track, so that is the cwd the operands resolve in.
    assert_eq!(calls[0][TURN_CWD_FIELD], serde_json::json!(root));
    assert!(calls[1].get(TURN_CWD_FIELD).is_none(), "{:?}", calls[1]);
    let id = calls[0]["hitl_id"].as_str().unwrap();
    let (_, call) = registry.take_eligible(id).unwrap();
    assert_eq!(call.track_root, root);
}
