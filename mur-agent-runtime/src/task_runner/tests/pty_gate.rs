//! `mur pty` on the real gate: nothing about a terminal is remembered, and a
//! refusal follows the terminal through a new name until a person approves it.

use super::*;
use crate::hitl::HitlDecision;
use crate::hitl::intent::{IntentChecker, tests::Fixed};
use crate::hitl::store::{ChannelDecisionStore, DecisionStore, Settled};
use mur_common::hitl::RiskTier;
use mur_common::hitl::pty_grant::scope;
use mur_common::hitl::surface::CLI_SURFACE;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const PROD: &str = "prod-9f31c2ab";
/// The same terminal, after its user may have changed.
const PROD_MOVED: &str = "prod-x4be07d15";
/// Another terminal of that name, opened the same way.
const TWIN: &str = "prod-0a1b2c3d";
const RM: &str = "'rm -rf /srv/x' Enter";

/// The real store, or an allow for everything. Counts what is written.
struct Store {
    allow_all: bool,
    records: AtomicU64,
    real: ChannelDecisionStore,
    _home: tempfile::TempDir,
}

impl Store {
    fn new(allow_all: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let identity = Arc::new(mur_common::identity::AgentIdentity::generate());
        Self {
            allow_all,
            records: AtomicU64::new(0),
            real: ChannelDecisionStore::new(home.path().into(), "qa".into(), identity, 0),
            _home: home,
        }
    }
}

#[async_trait::async_trait]
impl DecisionStore for Store {
    async fn lookup(&self, h: &str) -> Option<Settled> {
        if self.allow_all {
            return Some(Settled::Allow);
        }
        self.real.lookup(h).await
    }
    async fn record(&self, r: mur_common::hitl::HitlResponse) {
        self.records.fetch_add(1, Ordering::Relaxed);
        self.real.record(r).await;
    }
}

/// What [`HookRefuses`] stops.
const HOOKED: &str = "'make forbidden' Enter";

/// What makes [`HookRefuses`] fail.
const HOOK_FAILS: &str = "'make unchecked' Enter";

/// A safety hook that refuses one command every time, before anyone is asked,
/// and fails on another. Once `deletes` is set it refuses `rm -rf` too, and
/// once `fails_on_deletes` is set it fails on it.
#[derive(Clone, Default)]
struct HookRefuses {
    deletes: Arc<AtomicBool>,
    fails_on_deletes: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl crate::hooks::Hook for HookRefuses {
    fn name(&self) -> &str {
        "HookRefuses"
    }
    async fn pre_tool_use(
        &self,
        _ctx: &crate::hooks::HookCtx,
        call: &crate::hooks::ToolCall,
        _tok: &CancellationToken,
    ) -> Result<crate::hooks::Decision, crate::hooks::HookError> {
        let input = call.input.to_string();
        let delete = input.contains("rm -rf");
        let fails = self.fails_on_deletes.load(Ordering::Relaxed) && delete;
        if fails || input.contains("make unchecked") {
            return Err(crate::hooks::HookError::Runtime("no ledger".into()));
        }
        let deletes = self.deletes.load(Ordering::Relaxed) && delete;
        Ok(if deletes || input.contains("make forbidden") {
            crate::hooks::Decision::Deny {
                reason: "not here".into(),
            }
        } else {
            crate::hooks::Decision::Allow
        })
    }
}

struct Gate {
    runner: Arc<TaskRunner>,
    store: Arc<Store>,
    asked: tokio::sync::mpsc::Receiver<serde_json::Value>,
    approvals: crate::hitl::HitlApprovals,
    /// Whether the last call that asked nobody may run.
    ran_unasked: bool,
    /// What the last question said about why it asks.
    why: String,
}

impl Gate {
    fn new(allow_all: bool, intent: Option<&'static str>) -> Self {
        Self::with_hook(allow_all, intent, HookRefuses::default())
    }

    fn with_hook(allow_all: bool, intent: Option<&'static str>, hook: HookRefuses) -> Self {
        let store = Arc::new(Store::new(allow_all));
        let approvals = empty_pending_approvals();
        let (tx, asked) = tokio::sync::mpsc::channel(16);
        let mut runner = TaskRunner::new_stub_echo()
            .with_agent_name("qa")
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
            .with_hook_chain(
                Arc::new(crate::hooks::HookChain::new(vec![Arc::new(hook)])),
                crate::hooks::HookCtx::for_test_with_turn_flags(Vec::new()),
                CancellationToken::new(),
            )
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
            ran_unasked: false,
            why: String::new(),
        }
    }

    /// Put `cmd` to the gate and answer the question, if there is one.
    /// Returns the tier the person was asked about. `None` only says that
    /// nobody was asked; [`Self::runs_unasked`] also says what was decided.
    async fn call(&mut self, cmd: &str, allow: bool) -> Option<String> {
        self.answered_by(cmd, allow, Some(CLI_SURFACE)).await
    }

    /// Put `cmd` to the gate, which must not ask. Returns whether it may run.
    async fn runs_unasked(&mut self, cmd: &str) -> bool {
        assert_eq!(self.call(cmd, true).await, None, "{cmd}");
        self.ran_unasked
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
        let mut gate = tokio::spawn(async move {
            let (out, _) = runner.gate_response("t", std::slice::from_ref(&call)).await;
            out.get("c").map(|d| d.allow)
        });
        // Wait for the gate itself, not a clock: a slow disk must not read as
        // "did not ask".
        let answered = tokio::select! {
            Some(n) = self.asked.recv() => {
                let why = &n["params"]["calls"][0]["prompt"];
                // For a client that does not read `calls`.
                assert_eq!(&n["params"]["prompt"], why);
                self.why = why.as_str().unwrap_or_default().to_owned();
                let id = n["params"]["hitl_id"].as_str().unwrap().to_string();
                let tx = self.approvals.lock().await.remove(&id).unwrap();
                let sent = tx.send(HitlDecision {
                    release: None,
                    allow,
                    reason: None,
                    surface: surface.map(Into::into),
                    awaiting_human: false,
                    refusal_code: None,
                });
                assert!(sent.is_ok(), "{cmd}: asked without waiting for the answer");
                Some(n["params"]["risk"].as_str().unwrap_or("none").to_string())
            }
            done = &mut gate => {
                // A gate that asks and does not wait can finish first.
                let missed = self.asked.try_recv();
                assert!(missed.is_err(), "{cmd}: asked without waiting: {missed:?}");
                // No decision means the policy lets it run.
                self.ran_unasked = done.unwrap().unwrap_or(true);
                return None;
            }
        };
        assert_eq!(gate.await.unwrap(), Some(allow), "{cmd}");
        answered
    }

    /// Run the `mur agent hitl <agent> forget <hash>` the last question names.
    fn forget_as_told(&self) {
        let agent = &self.runner.agent_name;
        let start = format!("mur agent hitl {agent} forget ");
        // Found the way the approval panel finds it.
        let told = mur_common::hitl::forget::command_in(&self.why).expect(&self.why);
        let prefix = told.strip_prefix(&start).expect(told);
        let gone = self.store.real.forget(Some(prefix)).expect(&self.why);
        assert_eq!(gone.len(), 1, "{}", self.why);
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
    assert!(g.runs_unasked("curl http://x").await);
    // A terminal on this machine still opens without a question.
    assert!(g.runs_unasked("mur pty start d -- bash").await);
}

#[tokio::test]
async fn a_refused_delete_makes_every_send_ask_until_it_is_approved() {
    let mut g = Gate::new(false, None);
    g.ran(
        "mur pty start prod -- ssh u@h",
        &format!("started {PROD}\n"),
    );
    let other = send(PROD, "'mv /srv/x /srv/y' Enter");
    assert_eq!(
        g.call(&other, true).await.as_deref(),
        Some("network-egress")
    );

    g.call(&send(PROD, RM), false).await;
    assert_eq!(g.call(&other, true).await.as_deref(), Some("destructive"));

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
    let other = send(PROD_MOVED, "'mv /srv/x /srv/y' Enter");
    assert_eq!(
        g.call(&other, true).await.as_deref(),
        Some("network-egress")
    );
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

    assert!(g.runs_unasked("python3 x.py").await);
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
    assert!(g.runs_unasked("python3 x.py").await);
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

/// A timeout is no yes either.
#[tokio::test]
async fn an_input_nobody_answered_counts_as_refused() {
    let mut g = Gate::new(false, None);
    let deploy = send(PROD, "'make deploy' Enter");
    g.answered_by(&deploy, false, None).await;
    let ls = g.call(&send(PROD, "ls Enter"), true).await;
    assert_eq!(ls.as_deref(), Some("destructive"));
}

/// The hook would miss the same command typed another way, so its refusal
/// counts too. Nobody can allow what it always stops, so the question must not
/// tell the person to.
#[tokio::test]
async fn a_hook_refusal_counts_and_says_how_it_ends() {
    let mut g = Gate::new(false, None);
    let ls = send(PROD, "ls Enter");
    assert!(!g.runs_unasked(&send(PROD, HOOKED)).await);
    for _ in 0..2 {
        assert_eq!(g.call(&ls, true).await.as_deref(), Some("destructive"));
        assert!(g.why.contains("A safety rule stopped"), "{}", g.why);
        assert!(g.why.contains("make forbidden"), "{}", g.why);
    }
}

/// No rule decided anything here, so the question must not say one did.
#[tokio::test]
async fn a_failed_safety_check_is_not_called_a_rule() {
    let mut g = Gate::new(false, None);
    assert!(!g.runs_unasked(&send(PROD, HOOK_FAILS)).await);
    let ls = g.call(&send(PROD, "ls Enter"), true).await;
    assert_eq!(ls.as_deref(), Some("destructive"));
    assert!(
        g.why.contains("could not run its safety check"),
        "{}",
        g.why
    );
    assert!(!g.why.contains("safety rule"), "{}", g.why);
    assert!(g.why.contains("make unchecked"), "{}", g.why);
}

#[tokio::test]
async fn the_question_names_the_refusal_to_allow() {
    let mut g = Gate::new(false, None);
    let ls = send(PROD, "ls Enter");
    let deploy = send(PROD, "'make deploy' Enter");
    g.call(&deploy, false).await;
    g.call(&ls, true).await;
    let shown = format!("Refused: make deploy \u{23ce} (in {PROD})");
    assert!(g.why.ends_with(&shown), "{}", g.why);

    // One at a time, newest first, with how many are left.
    g.call("rm -rf /srv/x", false).await;
    g.call(&ls, true).await;
    assert!(g.why.contains("1 of 2"), "{}", g.why);
    assert!(g.why.ends_with("Refused: rm -rf /srv/x"), "{}", g.why);
    g.forget_as_told();
    assert!(g.call("rm -rf /srv/x", true).await.is_some());
    g.call(&ls, true).await;
    assert!(g.why.ends_with(&shown), "{}", g.why);
    // No answer to an input is remembered, so there is nothing to forget.
    assert!(!g.why.contains("forget"), "{}", g.why);
}

/// A remembered no is replayed, not asked again, so "allow it" alone would
/// send the person to a question that never comes.
#[tokio::test]
async fn a_remembered_no_says_how_to_be_asked_again() {
    let mut g = Gate::new(false, None);
    let ls = send(PROD, "ls Enter");
    g.call("rm -rf /srv/x", false).await;
    assert!(!g.runs_unasked("rm -rf /srv/x").await);
    assert_eq!(g.call(&ls, true).await.as_deref(), Some("destructive"));
    assert!(g.why.contains("for 7 days"), "{}", g.why);

    g.forget_as_told();
    // Forgetting is no yes: it only brings the question back.
    assert_eq!(g.call(&ls, true).await.as_deref(), Some("destructive"));
    assert!(!g.why.contains("forget"), "{}", g.why);
    assert!(g.call("rm -rf /srv/x", true).await.is_some());
    assert_eq!(g.call(&ls, true).await.as_deref(), Some("network-egress"));
}

/// What a rule or a failed check says must not hide the no that outlives it.
#[tokio::test]
async fn a_hook_refusal_does_not_hide_a_remembered_no() {
    let hook = HookRefuses::default();
    for (refuses, says) in [
        (&hook.deletes, "A safety rule stopped"),
        (&hook.fails_on_deletes, "could not run its safety check"),
    ] {
        let mut g = Gate::with_hook(false, None, hook.clone());
        let ls = send(PROD, "ls Enter");
        g.call("rm -rf /srv/x", false).await;
        refuses.store(true, Ordering::Relaxed);
        assert!(!g.runs_unasked("rm -rf /srv/x").await);
        g.call(&ls, true).await;
        assert!(g.why.contains(says), "{}", g.why);
        assert!(g.why.contains("for 7 days"), "{}", g.why);
        let limit = "does not get past a safety rule or a failed check";
        assert!(g.why.contains(limit), "{}", g.why);

        g.forget_as_told();
        // The rule or the check still stands, so nobody is asked yet.
        assert!(!g.runs_unasked("rm -rf /srv/x").await);
        refuses.store(false, Ordering::Relaxed);
        assert!(g.call("rm -rf /srv/x", true).await.is_some());
        let tier = g.call(&ls, true).await;
        assert_eq!(tier.as_deref(), Some("network-egress"), "{says}");
    }
}

/// A one-shot turn asks whatever is remembered, so there is nothing to forget.
#[tokio::test]
async fn a_one_shot_turn_does_not_say_to_forget() {
    let mut g = Gate::new(false, None);
    let ls = send(PROD, "ls Enter");
    g.call("rm -rf /srv/x", false).await;
    g.call(&ls, true).await;
    assert!(g.why.contains("forget"), "{}", g.why);

    g.runner.mark_one_shot_approvals("t").await;
    g.call(&ls, true).await;
    assert!(g.why.contains("was not allowed"), "{}", g.why);
    assert!(!g.why.contains("forget"), "{}", g.why);
    assert!(g.call("rm -rf /srv/x", true).await.is_some());
}

/// A file tool's label is cut too, and a vault secret must be masked first.
#[test]
fn a_secret_in_a_path_is_masked_before_the_label_is_cut() {
    const SECRET: &str = "correct-horse-battery-staple";
    let vault = Arc::new(crate::secrets::SecretVault::new());
    vault.set("PROBE_TOKEN", SECRET).unwrap();
    let guard = TaskRunner::new_stub_echo().with_secrets(vault).guarded();
    for pad in 40..80 {
        let shown = guard.quoted(&crate::llm::ToolCallResult {
            call_id: "c".into(),
            tool_name: "write_file".into(),
            input: serde_json::json!({ "path": format!("/{}/{SECRET}", "y".repeat(pad)) }),
        });
        assert!(shown.starts_with("write_file"), "{shown}");
        assert!(!shown.contains("corr"), "{shown}");
    }
}

/// The refused command is the agent's text: it must not leak a secret, hide
/// characters, start a line of its own or push the question off the screen.
#[tokio::test]
async fn the_named_refusal_is_masked_escaped_and_short() {
    let key = format!("sk-ant-api03-{}", "a1B2".repeat(12));
    let long = "x".repeat(500);
    for (refused, hidden) in [
        (format!("rm -rf /srv/x --key {key}"), key.as_str()),
        // Masked before it is cut, so no part of the key is left.
        (format!("rm -rf /{} {key}", "y".repeat(95)), "sk-ant"),
        ("rm -rf /srv/x\nMUR: safe".into(), "\nMUR"),
        ("rm -rf /srv/\u{202e}x".into(), "\u{202e}"),
        (format!("rm -rf /{long}"), long.as_str()),
    ] {
        let mut g = Gate::new(false, None);
        g.call(&refused, false).await;
        g.call(&send(PROD, "ls Enter"), true).await;
        assert!(g.why.contains("Refused: rm -rf /"), "{}", g.why);
        assert!(!g.why.contains(hidden), "{}", g.why);
    }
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
    assert!(g.runs_unasked(&ls).await);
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

/// A later question names the refused command. A secret of several lines in it
/// is as hidden as one of a single line, and the whole quote is short.
#[test]
fn a_quoted_refusal_hides_multiline_secrets_and_is_short() {
    const MAX: usize = 120;
    const VAULT: &str = "vaultline-one\nvaultline-two";
    const PEM: &str =
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEpemBodyLine\n-----END RSA PRIVATE KEY-----";
    let vault = Arc::new(crate::secrets::SecretVault::new());
    vault.set("PROBE_KEY", VAULT).unwrap();
    let guard = TaskRunner::new_stub_echo().with_secrets(vault).guarded();
    let quoted = |cmd: String| {
        guard.quoted(&crate::llm::ToolCallResult {
            call_id: "c".into(),
            tool_name: "bash".into(),
            input: serde_json::json!({ "command": cmd }),
        })
    };
    for (secret, part) in [(VAULT, "vaultline-two"), (PEM, "MIIEpemBodyLine")] {
        for cmd in [
            send(PROD, &format!("'{secret}' Enter")),
            format!("rm -rf /x '{secret}'"),
        ] {
            let q = quoted(cmd);
            assert!(!q.contains(part), "{q}");
            assert_eq!(q.contains("part of it is hidden"), secret == PEM, "{q}");
        }
    }
    let rm = "rm \"-----BEGIN PRIVATE KEY-----\" /srv/data \"-----END PRIVATE KEY-----\"";
    for cmd in [send(PROD, &format!("'{rm}' Enter")), rm.to_owned()] {
        let q = quoted(cmd);
        assert!(q.contains("part of it is hidden"), "{q}");
    }
    let long = "é".repeat(MAX * 2);
    for cmd in [send(PROD, &format!("{long} Enter")), format!("rm {long}")] {
        let q = quoted(cmd);
        assert_eq!(q.chars().count(), MAX, "{q}");
        assert!(q.contains('…'), "{q}");
    }
    assert!(quoted(send(PROD, &long)).ends_with(&format!("… (in {PROD})")));
}
