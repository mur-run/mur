//! `mur browser replay` core: drive a recorded [`Run`] against a fresh
//! Playwright MCP server with zero LLM calls (spec §6, layers L1/L2).
//!
//! Replay is its own MCP client — no agent sits on the other end. For each
//! step it either navigates (`goto`, after [`guard::check`]) or takes a
//! `browser_snapshot`, resolves the step's `locators[]` in priority order
//! against it via [`crate::locator`], and sends the step's tool with the
//! resolved ref as `target` (the @playwright/mcp 0.0.82 argument name).
//! With [`ReplayOptions::heal`], an element step whose locators all miss is
//! matched offline by [`crate::heal::find_heal`] and must be confirmed by the
//! next element step hitting directly (design spec D3).
//!
//! A step waits for its element, and an assert for its condition, until
//! [`ReplayOptions::wait_timeout`]: a `goto` returns at `load`, and a page that
//! renders after that (any SPA route) is not wrong, only not drawn yet. Only
//! looking is repeated: an action is never sent twice.
//!
//! The transport is behind [`ToolCaller`] so the step loop is tested without
//! spawning `npx`; [`StdioCaller`] is the production line-JSON-RPC client.

use crate::{
    guard,
    heal::{self, BudgetExceeded, HealEvent, HealStatus},
    locator::{self, Locator},
    recorder::{Action, Mode, Run, Step, call_for, is_secret_placeholder},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

#[cfg(test)]
mod heal_tests;
mod stdio;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wait_tests;

pub use stdio::{StdioCaller, replay_live};

/// Outcome of one replayed step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Passed,
    Healed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepOutcome {
    pub step: u32,
    pub status: StepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator_used: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Something suspect about the step, whatever its status. Today only an
    /// ambiguous target: the locator replay used matched several snapshot
    /// nodes and replay acted on the first. Never changes status or verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayReport {
    pub run: String,
    pub total: u32,
    pub passed: u32,
    pub failed: u32,
    pub healed: u32,
    pub steps: Vec<StepOutcome>,
    /// Every heal attempted this run, with its D3 status.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub heals: Vec<HealEvent>,
    /// Set when a `mode: test` run healed past its budget (D4): red, and
    /// the CLI exits non-zero after writing this report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_exceeded: Option<BudgetExceeded>,
    /// Steps whose heal was written back to `actions.yaml`. Always 0 from
    /// this crate: only the CLI fills it, after the rename succeeds.
    #[serde(default)]
    pub written_back: u32,
}

impl ReplayReport {
    fn new(run: &Run, steps: Vec<StepOutcome>, heals: Vec<HealEvent>) -> Self {
        let count = |s: StepStatus| steps.iter().filter(|o| o.status == s).count() as u32;
        Self {
            run: run.name.clone(),
            total: run.steps.len() as u32,
            passed: count(StepStatus::Passed),
            failed: count(StepStatus::Failed),
            healed: count(StepStatus::Healed),
            steps,
            heals,
            budget_exceeded: None,
            written_back: 0,
        }
    }

    /// Green / yellow / red, per spec §6.5.
    pub fn verdict(&self) -> &'static str {
        if self.failed > 0 || self.budget_exceeded.is_some() {
            "red"
        } else if self.healed > 0 {
            "yellow"
        } else {
            "green"
        }
    }

    /// Summary for the CLI: one line, plus a heal breakdown when any healed
    /// and a `warning:` line per step that carries a warning.
    pub fn summary(&self) -> String {
        let mut out = format!(
            "{} {}: {}/{} passed, {} failed, {} healed",
            self.verdict(),
            self.run,
            self.passed,
            self.total,
            self.failed,
            self.healed
        );
        if !self.heals.is_empty() {
            let count = |s: HealStatus| self.heals.iter().filter(|h| h.status == s).count();
            out.push_str(&format!(
                "\nhealed {} ({} verified, {} unverified, written back {})",
                self.healed,
                count(HealStatus::Verified),
                count(HealStatus::Unverified),
                self.written_back
            ));
        }
        for outcome in &self.steps {
            if let Some(warning) = &outcome.warning {
                out.push_str(&format!("\nwarning: step {} — {warning}", outcome.step));
            }
        }
        out
    }
}

/// Reject the run before anything is spawned if any `goto` leaves the
/// profile's allowlist. Checking up front means a bad step 9 never lets
/// steps 1–8 act on an authenticated session first.
pub fn check_navigation(run: &Run, allow: &[String]) -> Result<()> {
    // Every replay entry point (dry-run, live, in-process) passes through
    // here before anything is spawned, so this is where a live run is
    // refused: live sessions are interactive and are never replayed.
    if run.mode == Mode::Live {
        bail!(
            "run {:?} is a live session (mode: live); live runs are not replayed",
            run.name
        );
    }
    run.ensure_complete()?;
    for step in run.steps.iter().filter(|s| s.action == Action::Goto) {
        let url = step
            .value
            .as_deref()
            .with_context(|| format!("step {} (goto) has no URL", step.step))?;
        guard::check(url, allow).with_context(|| format!("step {}", step.step))?;
    }
    // Replay has no secret broker: it would type the placeholder itself into
    // the field, and may submit it.
    if let Some(step) = run
        .steps
        .iter()
        .find(|s| s.value.as_deref().is_some_and(is_secret_placeholder))
    {
        bail!(
            "step {} needs a password, which the recording does not keep and replay cannot fill in; \
             log in once with `mur browser auth` and record with that --profile instead",
            step.step
        );
    }
    Ok(())
}

/// `--dry-run`: validate navigation, report every step `Skipped`, spawn nothing.
pub fn dry_run(run: &Run, allow: &[String]) -> Result<ReplayReport> {
    check_navigation(run, allow)?;
    let steps = run
        .steps
        .iter()
        .map(|s| StepOutcome {
            step: s.step,
            status: StepStatus::Skipped,
            locator_used: None,
            message: None,
            warning: None,
        })
        .collect();
    Ok(ReplayReport::new(run, steps, Vec::new()))
}

/// How long a step keeps looking at the page before it fails:
/// Playwright's default `expect` timeout, so replay is as patient as the
/// assertions in the exported spec.
pub const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause between two looks at the page while a step waits.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Knobs for [`replay_with`].
#[derive(Debug, Clone, Copy)]
pub struct ReplayOptions {
    /// Try an offline heal when every locator of an element step misses.
    pub heal: bool,
    /// Heal budget as a share of element steps; enforced in `mode: test` only.
    pub max_heal_ratio: f32,
    /// How long a step waits for its element, or an assert for its condition,
    /// before it fails. Zero looks once.
    pub wait_timeout: Duration,
}

impl ReplayOptions {
    /// Heal off, default budget, default wait.
    pub const DEFAULT: Self = Self {
        heal: false,
        max_heal_ratio: heal::DEFAULT_HEAL_RATIO,
        wait_timeout: DEFAULT_WAIT_TIMEOUT,
    };
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Sends one MCP `tools/call` and returns the JSON-RPC `result` object.
pub trait ToolCaller {
    fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> impl std::future::Future<Output = Result<Value>> + Send;
}

/// Replay `run` over `caller`. Navigation is guard-checked before the first
/// call. In `mode: test` the first failure stops the run (rest `Skipped`); in
/// `mode: automation` a failed assertion is logged but not fatal (spec §3).
///
/// A heal stays `Pending` until the next element step: a direct hit verifies
/// it; a failure, a second heal, or any failure in between rolls it back,
/// marks the healed step `Failed`, and stops the run. Still `Pending` at the
/// end → `Unverified`.
///
/// In `mode: test`, heals that were not rolled back are held to
/// `opts.max_heal_ratio` of the element steps; going over still returns
/// `Ok`, with [`ReplayReport::budget_exceeded`] set (D4).
pub async fn replay_with<C: ToolCaller + Send>(
    run: &Run,
    allow: &[String],
    opts: ReplayOptions,
    caller: &mut C,
) -> Result<ReplayReport> {
    check_navigation(run, allow)?;
    let mut outcomes: Vec<StepOutcome> = Vec::with_capacity(run.steps.len());
    let mut heals: Vec<HealEvent> = Vec::new();
    // (index into `outcomes`, index into `heals`) of the heal awaiting proof.
    let mut pending: Option<(usize, usize)> = None;
    let mut stopped = false;
    for step in &run.steps {
        if stopped {
            outcomes.push(skipped(step, None));
            continue;
        }
        let mut warning = None;
        let mut outcome = match run_step(step, opts, caller, &mut warning).await {
            Ok(hit) => {
                let status = if hit.heal.is_some() {
                    StepStatus::Healed
                } else {
                    StepStatus::Passed
                };
                if let Some(p) = pending.take() {
                    if hit.heal.is_some() {
                        // Two heals cannot vouch for each other.
                        let why = format!(
                            "step {} also needed a heal, so neither is verified",
                            step.step
                        );
                        roll_back(&mut outcomes, &mut heals, p, &why);
                        stopped = true;
                    } else if heal::is_element_step(step.action) {
                        heals[p.1].status = HealStatus::Verified;
                        log_heal(&heals[p.1]);
                    } else {
                        pending = Some(p);
                    }
                }
                let mut outcome = StepOutcome {
                    step: step.step,
                    status,
                    locator_used: hit.locator,
                    message: None,
                    warning: None,
                };
                if let Some(mut event) = hit.heal {
                    outcome.message = Some(heal_note(&event));
                    if stopped {
                        event.status = HealStatus::RolledBack;
                        outcome.status = StepStatus::Failed;
                        outcome.message = Some(format!(
                            "{} — {}, but the previous heal was rolled back",
                            step.intent,
                            heal_note(&event)
                        ));
                    } else {
                        pending = Some((outcomes.len(), heals.len()));
                    }
                    log_heal(&event);
                    heals.push(event);
                }
                outcome
            }
            Err(error) => {
                // Any failure while a heal awaits proof makes the page state
                // untrustworthy, even an assert automation would let slide.
                if let Some(p) = pending.take() {
                    let why = format!("step {} failed: {error:#}", step.step);
                    roll_back(&mut outcomes, &mut heals, p, &why);
                    stopped = true;
                }
                if !stopped && run.mode == Mode::Automation && step.action.is_assert() {
                    skipped(
                        step,
                        Some(format!(
                            "assertion not enforced in automation mode: {error:#}"
                        )),
                    )
                } else {
                    stopped = true;
                    StepOutcome {
                        step: step.step,
                        status: StepStatus::Failed,
                        locator_used: None,
                        message: Some(format!("{} — {error:#}", step.intent)),
                        warning: None,
                    }
                }
            }
        };
        // Kept whatever the status: an ambiguous target matters most when the
        // step then fails. Logged at `info` like `log_heal`: the summary is
        // what the user reads, and the CLI's `warn` filter would print it twice.
        if let Some(warning) = &warning {
            tracing::info!(
                step = outcome.step,
                warning = warning.as_str(),
                "browser replay warning"
            );
        }
        outcome.warning = warning;
        tracing::debug!(
            step = outcome.step,
            action = ?step.action,
            status = ?outcome.status,
            locator = outcome.locator_used.as_deref().unwrap_or(""),
            message = outcome.message.as_deref().unwrap_or(""),
            "replayed step"
        );
        outcomes.push(outcome);
    }
    if let Some((_, h)) = pending {
        heals[h].status = HealStatus::Unverified;
        log_heal(&heals[h]);
    }
    let mut report = ReplayReport::new(run, outcomes, heals);
    if run.mode == Mode::Test {
        report.budget_exceeded = check_budget(run, &report.heals, opts.max_heal_ratio);
    }
    Ok(report)
}

/// D4: denominator is element steps; rolled-back heals already failed their
/// step, so they do not count against the budget.
fn check_budget(run: &Run, heals: &[HealEvent], max_ratio: f32) -> Option<BudgetExceeded> {
    let total = run
        .steps
        .iter()
        .filter(|s| heal::is_element_step(s.action))
        .count() as u32;
    let healed = heals
        .iter()
        .filter(|h| h.status != HealStatus::RolledBack)
        .count() as u32;
    let over = BudgetExceeded::check(healed, total, max_ratio);
    if let Some(b) = &over {
        tracing::info!(
            healed = b.healed,
            total = b.total,
            allowed = b.allowed,
            max_ratio = b.max_ratio,
            "heal budget exceeded"
        );
    }
    over
}

/// Undo a pending heal: the event is `RolledBack` and its step `Failed`.
fn roll_back(
    outcomes: &mut [StepOutcome],
    heals: &mut [HealEvent],
    (o, h): (usize, usize),
    why: &str,
) {
    let event = &mut heals[h];
    event.status = HealStatus::RolledBack;
    let note = heal_note(event);
    let outcome = &mut outcomes[o];
    outcome.status = StepStatus::Failed;
    outcome.message = Some(format!("{note}, rolled back: {why}"));
    log_heal(event);
}

/// The "healed onto {node} (score {score})" phrasing shared by every heal
/// outcome message, so `Verified`/`RolledBack` variants never drift apart.
fn heal_note(event: &HealEvent) -> String {
    format!("healed onto {} (score {:.2})", event.node, event.score)
}

fn log_heal(event: &HealEvent) {
    tracing::info!(
        step = event.step,
        status = ?event.status,
        score = event.score,
        node = event.node.as_str(),
        "browser replay heal"
    );
}

fn skipped(step: &Step, message: Option<String>) -> StepOutcome {
    StepOutcome {
        step: step.step,
        status: StepStatus::Skipped,
        locator_used: None,
        message,
        warning: None,
    }
}

/// A step that ran: the locator that hit, and the heal it took, if any.
struct Hit {
    locator: Option<String>,
    heal: Option<HealEvent>,
}

/// Why a step failed. Only `LocateMiss` may be healed: once anything has
/// been sent to Playwright (an action, or a testid fallback selector), a
/// failure means the page refused it, not that the recording is stale.
#[derive(Debug)]
enum StepError {
    /// Nothing in `locators[]` resolved and there was no testid to fall back on.
    LocateMiss(anyhow::Error),
    /// The step's tool ran and answered `isError`: the page refused the
    /// action, or an assert's condition does not hold.
    Refused(anyhow::Error),
    /// Everything else: snapshot, argument shaping, or the transport.
    Action(anyhow::Error),
}

impl StepError {
    /// Whether `action` may be tried again after failing this way: its element
    /// is not there yet (so nothing was sent), or an assert's condition does
    /// not hold yet. An action the page refused may have had an effect. A
    /// broken transport, or a step that cannot be shaped into a call, fails
    /// the same way every time.
    fn may_retry(&self, action: Action) -> bool {
        match self {
            StepError::LocateMiss(_) => true,
            StepError::Refused(_) => action.is_assert(),
            StepError::Action(_) => false,
        }
    }

    /// Say that the step was waited on, so the report does not read like
    /// a timing problem.
    fn after_waiting(self, waited: Duration) -> Self {
        let note = format!("still failing after waiting {waited:?} for the page");
        match self {
            StepError::LocateMiss(e) => StepError::LocateMiss(e.context(note)),
            StepError::Refused(e) => StepError::Refused(e.context(note)),
            StepError::Action(e) => StepError::Action(e.context(note)),
        }
    }
}

impl From<anyhow::Error> for StepError {
    fn from(error: anyhow::Error) -> Self {
        StepError::Action(error)
    }
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StepError::LocateMiss(e) | StepError::Refused(e) | StepError::Action(e) => {
                write!(f, "{e:#}")
            }
        }
    }
}

/// Run one step. The page is looked at again every [`POLL_INTERVAL`] until the
/// step's element is there and, for an assert, its condition holds, or
/// `opts.wait_timeout` is up. An assert only reads the page, so repeating it
/// changes nothing; any other tool call is sent at most once.
///
/// `warning` describes the attempt whose result is returned.
async fn run_step<C: ToolCaller + Send>(
    step: &Step,
    opts: ReplayOptions,
    caller: &mut C,
    warning: &mut Option<String>,
) -> Result<Hit, StepError> {
    let deadline = Instant::now() + opts.wait_timeout;
    loop {
        let last = Instant::now() >= deadline;
        *warning = None;
        // Before the last look a missing element may only mean the page is
        // still rendering, which is not a stale locator: no heal until then.
        match attempt_step(step, opts.heal, last, caller, warning).await {
            Err(error) if error.may_retry(step.action) => {
                if last {
                    return Err(match opts.wait_timeout {
                        Duration::ZERO => error,
                        waited => error.after_waiting(waited),
                    });
                }
                let next = (Instant::now() + POLL_INTERVAL).min(deadline);
                tokio::time::sleep_until(next).await;
            }
            done => return done,
        }
    }
}

/// One attempt at a step. A `LocateMiss` on an element step is healed here
/// when `heal`, on the `last` look only; the healed ref is used for this call
/// only.
///
/// `warning` is filled as soon as the target resolves ambiguously, before
/// the tool call, so it is kept even when the call then fails.
async fn attempt_step<C: ToolCaller + Send>(
    step: &Step,
    heal: bool,
    last: bool,
    caller: &mut C,
    warning: &mut Option<String>,
) -> Result<Hit, StepError> {
    let (tool, mut args) = call_for(step)?;
    let mut hit = Hit {
        locator: None,
        heal: None,
    };
    if step.action.needs_locator() {
        let snapshot = caller.call_tool("browser_snapshot", json!({})).await?;
        let nodes = locator::parse_snapshot(&tool_text(ensure_ok("browser_snapshot", &snapshot)?));
        let reference = match resolve_target(step, &nodes) {
            Ok(target) => {
                // `browser_press_key` (0.0.82) takes only `{ key }`: the key
                // goes to whatever has focus, so no element was picked.
                if target.matches > 1 && step.action != Action::Press {
                    *warning = Some(format!(
                        "{} matched {} elements; replay used the first ({})",
                        target.locator, target.matches, target.reference
                    ));
                }
                hit.locator = Some(target.locator);
                target.reference
            }
            Err(StepError::LocateMiss(miss))
                if heal && last && heal::is_element_step(step.action) =>
            {
                let found = heal::find_heal(step, &nodes).map_err(|declined| {
                    StepError::LocateMiss(miss.context(format!("heal declined: {declined}")))
                })?;
                hit.locator = found.to.first().cloned();
                hit.heal = Some(HealEvent {
                    step: step.step,
                    from: step.locators.clone(),
                    to: found.to,
                    node: found.chosen.node,
                    score: found.chosen.score,
                    reason: format!(
                        "no locator matched the page: [{}]",
                        step.locators.join(", ")
                    ),
                    status: HealStatus::Pending,
                });
                found.reference
            }
            Err(e) => return Err(e),
        };
        // The snapshot node behind the ref; `None` for a selector.
        let node = nodes.iter().find(|n| n.reference == reference);
        let selected = match node {
            None if step.action == Action::AssertValue => node_at(caller, &reference).await?,
            _ => None,
        };
        // Playwright answers at once when a selector matches nothing. On the
        // last look the action is sent anyway, for Playwright's own reason.
        if node.is_none() && !step.action.is_assert() && !last {
            let shown = caller
                .call_tool("browser_snapshot", json!({"target": reference}))
                .await?;
            ensure_ok("browser_snapshot", &shown).map_err(StepError::LocateMiss)?;
        }
        args = assert_args(step, args, node.or(selected.as_ref()), reference)?;
    }
    // `browser_select_option` takes an array; `call_for` stores the scalar.
    if step.action == Action::Select
        && let Some(values) = args.get_mut("values")
        && let Value::String(one) = values.take()
    {
        *values = json!([one]);
    }
    let response = caller.call_tool(&tool, args).await?;
    ensure_ok(&tool, &response).map_err(StepError::Refused)?;
    Ok(hit)
}

/// The snapshot node of the element a selector names. `browser_verify_value`
/// reads a checkbox and a text field differently, so it has to be told which
/// one it gets. `None` when nothing matches yet: the assert then reports that
/// itself, and is retried.
async fn node_at<C: ToolCaller + Send>(
    caller: &mut C,
    selector: &str,
) -> Result<Option<locator::SnapshotNode>> {
    let shown = caller
        .call_tool("browser_snapshot", json!({"target": selector}))
        .await?;
    let found = ensure_ok("browser_snapshot", &shown).ok();
    Ok(found.and_then(|r| locator::parse_snapshot(&tool_text(r)).into_iter().next()))
}

/// A resolved step target: the raw locator that hit, the `target` to send,
/// and how many snapshot nodes that locator matches.
struct Target {
    locator: String,
    reference: String,
    /// Above 1: `reference` is the first match and may be the wrong element.
    matches: usize,
}

/// Resolve `locators[]` in priority order against the snapshot. The first
/// locator that hits wins even when it matches several nodes, exactly as
/// before; the count only lets the caller warn about it.
fn resolve_target(step: &Step, nodes: &[locator::SnapshotNode]) -> Result<Target, StepError> {
    step.locators
        .iter()
        .find_map(|raw| {
            let parsed = Locator::parse(raw).ok()?;
            locator::resolve(&parsed, nodes).map(|reference| Target {
                locator: raw.clone(),
                reference,
                matches: locator::match_count(&parsed, nodes),
            })
        })
        // Real Playwright snapshots never carry data-testid, so a testid
        // cannot hit above. Only when nothing verifiable hit, hand the
        // first testid to Playwright as a selector; 0.0.82 resolves
        // non-ref `target`s itself and errors if nothing matches. Its
        // actions are strict, so a selector matching several elements
        // fails the step instead of silently picking one: never ambiguous.
        .or_else(|| {
            step.locators
                .iter()
                .find_map(|raw| match Locator::parse(raw) {
                    Ok(Locator::TestId(id)) => Some(Target {
                        locator: raw.clone(),
                        reference: testid_selector(&id),
                        matches: 1,
                    }),
                    // Strict too, and only recorded when no snapshot locator
                    // named the element alone.
                    Ok(Locator::Playwright(expr)) => Some(Target {
                        locator: raw.clone(),
                        reference: expr,
                        matches: 1,
                    }),
                    _ => None,
                })
        })
        .ok_or_else(|| {
            StepError::LocateMiss(anyhow::anyhow!(
                "no locator matched the page: [{}]",
                step.locators.join(", ")
            ))
        })
}

/// Shape the final `arguments` for @playwright/mcp 0.0.82. Non-assert
/// actions get the resolved `target`; each `browser_verify_*` tool has its
/// own schema, so asserts are rebuilt from scratch.
fn assert_args(
    step: &Step,
    args: Value,
    node: Option<&locator::SnapshotNode>,
    reference: String,
) -> Result<Value> {
    let value = args.get("value").or_else(|| args.get("text")).cloned();
    Ok(match step.action {
        // { role, accessibleName } — Playwright runs getByRole itself.
        Action::AssertVisible => {
            let node = node.with_context(|| {
                "assert_visible needs a role locator that is in the snapshot; \
                 a testid selector has no role/accessible name to verify"
            })?;
            json!({"role": node.role, "accessibleName": node.name})
        }
        // `assert_text` never resolves a locator (see `needs_locator`), so
        // it never reaches here; its `{ text }` args come from `call_for`.
        // { type, element, target, value }
        Action::AssertValue => json!({
            "type": verify_value_type(node.map(|n| n.role.as_str())),
            "element": step.intent,
            "target": reference,
            "value": value,
        }),
        _ => {
            let mut args = args;
            if let Some(obj) = args.as_object_mut() {
                // 0.0.82 names the element argument `target` (a snapshot ref
                // like `e7` or a selector); `ref` is rejected.
                obj.insert("target".into(), Value::String(reference));
            }
            args
        }
    })
}

/// Map a snapshot role onto `browser_verify_value`'s `type` enum
/// (`textbox|checkbox|radio|combobox|slider`). Anything else — including a
/// selector that matches nothing yet — is read via `inputValue`, i.e. textbox.
fn verify_value_type(role: Option<&str>) -> &'static str {
    match role {
        Some("checkbox") => "checkbox",
        Some("radio") => "radio",
        Some("combobox") => "combobox",
        Some("slider") => "slider",
        _ => "textbox",
    }
}

/// CSS attribute selector for a `data-testid`, quoted and escaped.
fn testid_selector(id: &str) -> String {
    let escaped = id.replace('\\', "\\\\").replace('"', "\\\"");
    format!("[data-testid=\"{escaped}\"]")
}

/// MCP tool failures arrive as successful results with `isError: true`.
fn ensure_ok<'a>(tool: &str, result: &'a Value) -> Result<&'a Value> {
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        bail!("{tool} failed: {}", tool_text(result));
    }
    Ok(result)
}

/// Concatenate the `text` parts of an MCP tool result.
fn tool_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}
