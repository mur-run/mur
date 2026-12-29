//! `mur pty` on the real gate: nothing about a terminal is remembered, and a
//! refusal follows the terminal through a new name until a person approves it.

use super::*;
use crate::hitl::HitlDecision;
use crate::hitl::intent::{IntentChecker, tests::Fixed};
use crate::hitl::store::{DecisionStore, Settled};
use mur_common::hitl::RiskTier;
use mur_common::hitl::pty_grant::scope;
use mur_common::hitl::surface::CLI_SURFACE;
use std::time::Duration;

const PROD: &str = "prod-9f31c2ab";
/// The same terminal, after its user may have changed.
const PROD_MOVED: &str = "prod-x4be07d15";
/// Another terminal of that name, opened the same way.
const TWIN: &str = "prod-0a1b2c3d";
const RM: &str = "'rm -rf /srv/x' Enter";

/// Remembers an allow for everything, and counts what is written.
#[derive(Default)]
struct Store {
    allow_all: bool,
    records: AtomicU64,
}

#[async_trait::async_trait]
impl DecisionStore for Store {
    async fn lookup(&self, _h: &str) -> Option<Settled> {
        self.allow_all.then_some(Settled::Allow)
    }
    async fn record(&self, _r: mur_common::hitl::HitlResponse) {
        self.records.fetch_add(1, Ordering::Relaxed);
    }
}

struct Gate {
    runner: Arc<TaskRunner>,
    store: Arc<Store>,
    asked: tokio::sync::mpsc::Receiver<serde_json::Value>,
    approvals: crate::hitl::HitlApprovals,
    /// What the last question said about why it asks.
    why: String,
}

impl Gate {
    fn new(allow_all: bool, intent: Option<&'static str>) -> Self {
        let store = Arc::new(Store {
            allow_all,
            ..Default::default()
        });
        let approvals = empty_pending_approvals();
        let (tx, asked) = tokio::sync::mpsc::channel(16);
        let mut runner = TaskRunner::new_stub_echo()
            .with_sandbox_enforcing(true)
            .with_tools(vec![Arc::new(CountingBashTool::default())])
            .with_tools_policy(vec![mur_common::agent::ToolRule {
                pattern: "bash".into(),
                policy: mur_common::agent::ToolPolicy::Allow,
                risk: None,
                bypass_builtin_tier_floor: Default::default(),
            }])
            .with_decision_store(store.clone())
            .with_pending_approvals(approvals.clone())
            .with_notifier(tx)
            .with_hitl_timeout_secs(5);
        if let Some(reply) = intent {
            runner = runner.with_intent_checker(Arc::new(IntentChecker::new(
                Arc::new(Fixed(Ok(reply), Duration::ZERO)),
                Duration::from_secs(1),
            )));
        }
        Self {
            runner: Arc::new(runner),
            store,
            asked,
            approvals,
            why: String::new(),
        }
    }

    /// Put `cmd` to the gate and answer the question, if there is one.
    /// Returns the tier the person was asked about.
    async fn call(&mut self, cmd: &str, allow: bool) -> Option<String> {
        self.answered_by(cmd, allow, Some(CLI_SURFACE)).await
    }

    async fn answered_by(
        &mut self,
        cmd: &str,
        allow: bool,
        surface: Option<&str>,
    ) -> Option<String> {
        let call = crate::llm::ToolCallResult {
            call_id: "c".into(),
            tool_name: "bash".into(),
            input: serde_json::json!({ "command": cmd }),
        };
        let runner = self.runner.clone();
        let gate = tokio::spawn(async move {
            let (out, _) = runner.gate_response("t", std::slice::from_ref(&call)).await;
            out.get("c").map(|d| d.allow)
        });
        let answered = tokio::select! {
            Some(n) = self.asked.recv() => {
                let why = &n["params"]["calls"][0]["prompt"];
                // For a client that does not read `calls`.
                assert_eq!(&n["params"]["prompt"], why);
                self.why = why.as_str().unwrap_or_default().to_owned();
                let id = n["params"]["hitl_id"].as_str().unwrap().to_string();
                let tx = self.approvals.lock().await.remove(&id).unwrap();
                let _ = tx.send(HitlDecision {
                    release: None,
                    allow,
                    reason: None,
                    surface: surface.map(Into::into),
                    awaiting_human: false,
                    refusal_code: None,
                });
                Some(n["params"]["risk"].as_str().unwrap_or("none").to_string())
            }
            () = tokio::time::sleep(Duration::from_millis(300)) => None,
        };
        let decided = gate.await.unwrap();
        if answered.is_some() {
            assert_eq!(decided, Some(allow), "{cmd}");
        }
        answered
    }

    /// Show the runtime a finished `bash` call.
    fn ran(&self, cmd: &str, output: &str) {
        crate::tools::guarded::lock_terminals(&self.runner.terminals).note(cmd, output);
    }
}

fn send(name: &str, args: &str) -> String {
    format!("mur pty send {name} {args}")
}

#[tokio::test]
async fn terminal_calls_ask_again_and_leave_no_standing_answer() {
    let mut g = Gate::new(true, None);
    for cmd in [
        send(PROD, "ls Enter"),
        "mur pty start prod -- ssh u@h".into(),
    ] {
        for _ in 0..2 {
            let tier = g.call(&cmd, true).await;
            assert_eq!(tier.as_deref(), Some("network-egress"), "{cmd}");
        }
    }
    assert_eq!(g.store.records.load(Ordering::Relaxed), 0);
    // The same store does answer an ordinary call.
    assert_eq!(g.call("curl http://x", true).await, None);
    // A terminal on this machine still opens without a question.
    assert_eq!(g.call("mur pty start d -- bash", true).await, None);
}

#[tokio::test]
async fn a_refused_delete_makes_every_send_ask_until_it_is_approved() {
    let mut g = Gate::new(false, None);
    g.ran(
        "mur pty start prod -- ssh u@h",
        &format!("started {PROD}\n"),
    );
    let find = send(PROD, "'find /srv/x -delete' Enter");
    assert_eq!(g.call(&find, true).await.as_deref(), Some("network-egress"));

    g.call(&send(PROD, RM), false).await;
    assert_eq!(g.call(&find, true).await.as_deref(), Some("destructive"));

    // Approved under the terminal's next name, chained with a look at it.
    g.ran(
        &send(PROD, "Up"),
        &format!("{PROD} is now {PROD_MOVED} (why)\n"),
    );
    let again = format!(
        "{} && mur pty wait {PROD_MOVED} --for x",
        send(PROD_MOVED, RM)
    );
    g.call(&again, true).await;
    let find = send(PROD_MOVED, "'find /srv/x -delete' Enter");
    assert_eq!(g.call(&find, true).await.as_deref(), Some("network-egress"));
}

#[tokio::test]
async fn approving_the_same_text_in_another_terminal_clears_nothing() {
    let mut g = Gate::new(false, None);
    g.ran("mur pty start dbg -- ssh a", "started dbg-9f31c2ab\n");
    g.ran("mur pty start dbg -- ssh b", "started dbg-4be07d15\n");
    g.call(&send("dbg-9f31c2ab", RM), false).await;
    g.call(&send("dbg-4be07d15", RM), true).await;
    let ls = send("dbg-9f31c2ab", "ls Enter");
    assert_eq!(g.call(&ls, true).await.as_deref(), Some("destructive"));
}

#[tokio::test]
async fn only_a_person_clears_a_refusal() {
    let mut g = Gate::new(false, None);
    g.call(&send(PROD, RM), false).await;
    g.answered_by(&send(PROD, RM), true, Some("reviewer")).await;
    let ls = send(PROD, "ls Enter");
    assert_eq!(g.call(&ls, true).await.as_deref(), Some("destructive"));
}

/// The same command can be typed in too many ways to look for it, so a no ends
/// what was allowed for any terminal.
#[tokio::test]
async fn after_a_no_nothing_allowed_earlier_covers_a_terminal() {
    let deploy = "'make deploy' Enter";
    for (refused, name, later) in [
        (deploy, PROD, "make Space deploy Enter"),
        (deploy, PROD, "'A=1 make deploy' Enter"),
        (deploy, PROD, "'env -i make deploy' Enter"),
        (deploy, PROD, "ls Enter"),
        (deploy, PROD_MOVED, "ls Enter"),
        (deploy, TWIN, deploy),
        ("'make deploy 2>&1 | tee log' Enter", PROD, deploy),
        ("'make deplox' BSpace y Enter", PROD, deploy),
        ("junk C-u 'make deploy' Enter", PROD, deploy),
        ("Up Enter", PROD, deploy),
        ("\"$x\" Enter", PROD, deploy),
    ] {
        let mut g = Gate::new(false, None);
        g.ran(
            "mur pty start prod -- ssh u@h",
            &format!("started {PROD}\n"),
        );
        let later = send(name, later);
        assert_eq!(
            g.call(&later, true).await.as_deref(),
            Some("network-egress")
        );
        assert!(scope(&later, RiskTier::NetworkEgress).is_ok(), "{later}");

        g.call(&send(PROD, refused), false).await;
        let tier = g.call(&later, true).await;
        assert_eq!(tier.as_deref(), Some("destructive"), "{refused}: {later}");
        assert!(scope(&later, RiskTier::Destructive).is_err(), "{later}");
        assert!(g.why.contains("was not allowed"), "{}", g.why);
    }
}

#[tokio::test]
async fn a_no_holds_until_that_input_is_allowed_in_that_terminal() {
    let mut g = Gate::new(false, None);
    for name in [PROD, TWIN] {
        g.ran(
            "mur pty start prod -- ssh u@h",
            &format!("started {name}\n"),
        );
    }
    let ls = send(PROD, "ls Enter");
    g.call(&send(PROD, "'make deploy' Enter"), false).await;

    assert_eq!(g.call("python3 x.py", true).await, None);
    // A yes to it elsewhere, to half of it at a time or to something else ends
    // nothing.
    let elsewhere = send(TWIN, "'make deploy' Enter");
    let halves = send(PROD, "make Space") + " || " + &send(PROD, "deploy Enter");
    for other in [&elsewhere, &halves, &ls, &ls] {
        assert_eq!(g.call(other, true).await.as_deref(), Some("destructive"));
    }
    // The same bytes, written another way.
    g.call(&send(PROD, "make Space deploy C-m"), true).await;
    assert_eq!(g.call(&ls, true).await.as_deref(), Some("network-egress"));
    assert_eq!(g.why, "");

    // Refused while a delete is open: that does not make it a delete too.
    g.call(&send(PROD, RM), false).await;
    g.call(&ls, false).await;
    g.call(&send(PROD, RM), true).await;
    assert_eq!(g.call("python3 x.py", true).await, None);
    assert_eq!(g.call(&ls, true).await.as_deref(), Some("destructive"));
}

/// `Up` and the text of its escape sequence reach a full-screen program as
/// different keys.
#[tokio::test]
async fn a_key_and_text_that_looks_like_it_are_not_the_same_input() {
    let mut g = Gate::new(false, None);
    g.call(&send(PROD, "Up"), false).await;
    g.call(&send(PROD, "Escape '[A'"), true).await;
    let ls = g.call(&send(PROD, "ls Enter"), true).await;
    assert_eq!(ls.as_deref(), Some("destructive"));
}

/// A timeout or a hook's refusal is no yes either.
#[tokio::test]
async fn an_input_nobody_answered_counts_as_refused() {
    let mut g = Gate::new(false, None);
    let deploy = send(PROD, "'make deploy' Enter");
    g.answered_by(&deploy, false, None).await;
    let ls = g.call(&send(PROD, "ls Enter"), true).await;
    assert_eq!(ls.as_deref(), Some("destructive"));
}

#[tokio::test]
async fn no_hitl_does_not_type_into_a_terminal_after_a_no() {
    let mut g = Gate::new(false, None);
    let deploy = send(PROD, "'make deploy' Enter");
    let ls = send(PROD, "ls Enter");
    g.call(&deploy, false).await;
    g.runner
        .attach_startup_waiver(super::startup_waiver::waiver());
    assert_eq!(g.call(&ls, true).await.as_deref(), Some("destructive"));
    g.call(&deploy, true).await;
    assert_eq!(g.call(&ls, true).await, None);
}

#[tokio::test]
async fn the_intent_check_rates_what_a_send_types() {
    let mut g = Gate::new(false, Some("destructive"));
    let drop_table = send(PROD, "'DROP TABLE x;' Enter");
    assert_eq!(
        g.call(&drop_table, true).await.as_deref(),
        Some("destructive")
    );
    let curl = g.call("curl http://x", true).await;
    assert_eq!(curl.as_deref(), Some("network-egress"));
}
