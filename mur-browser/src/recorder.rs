//! Frozen contract for slice 2: the `Step` schema written to
//! `runs/<name>/actions.yaml` (SPEC §3.2).
//!
//! Slice 1 ships the types, serde round-trip, and the **schema validation**
//! that decides whether a step may be written at all. The interception logic
//! (turning a `browser_click` into a `Step`) is slice 2's job and lives in
//! `RecordHook` (not here yet).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;

use coverage::Coverage;

use crate::{
    locator::{Locator, SnapshotNode, candidates_for_ref, match_count, parse_snapshot},
    proxy::{Decision, Downstream, Hook, Request},
};

mod coverage;
mod echo;
mod password;
mod reject;
mod save;

pub use reject::Reject;
use reject::{add_note, add_save_note, add_unfinished_note};

/// What a recorded step does. Mirrors the Playwright MCP tool it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Goto,
    Click,
    Fill,
    Select,
    Press,
    Hover,
    AssertVisible,
    AssertText,
    AssertValue,
}

impl Action {
    /// Whether this action addresses an element (needs `locators`).
    ///
    /// `assert_text` does not: replay sends `browser_verify_text_visible
    /// {text}`, a page-wide check, so a locator could only make the step
    /// fail when the text is visible (stale locator) or copy page content
    /// into the yaml (a `text:` locator on a raw-JSON page).
    ///
    /// `press` does not either: `browser_press_key` takes only `{ key }` and
    /// the key goes to whatever has focus.
    pub fn needs_locator(self) -> bool {
        !matches!(self, Action::Goto | Action::AssertText | Action::Press)
    }

    /// Whether replay should fail the run when this step misses
    /// (assertions only matter in `mode: test`).
    pub fn is_assert(self) -> bool {
        matches!(
            self,
            Action::AssertVisible | Action::AssertText | Action::AssertValue
        )
    }

    /// The Playwright MCP tool name replay must send for this action.
    ///
    /// This is the **reverse** of `RecordHook::action_for`'s match: where
    /// several tool names record as the same `Action` (`browser_type` /
    /// `browser_fill` both become `Fill`), `tool_name` picks the one
    /// `action_for` lists first, so `tool_name(a).pipe(action_for) == a`
    /// round-trips (see `tests::tool_name_round_trips_through_action_for`).
    pub fn tool_name(self) -> &'static str {
        match self {
            Action::Goto => "browser_navigate",
            Action::Click => "browser_click",
            Action::Fill => "browser_type",
            Action::Select => "browser_select_option",
            Action::Press => "browser_press_key",
            Action::Hover => "browser_hover",
            Action::AssertVisible => "browser_verify_element_visible",
            Action::AssertText => "browser_verify_text_visible",
            Action::AssertValue => "browser_verify_value",
        }
    }
}

/// The `arguments` key that carries a step's `value`, keyed by [`Action`].
///
/// Single source of truth for both directions: `RecordHook::value_for` reads
/// it out of a live MCP request, [`call_for`] writes it back in for replay.
/// `None` means this action has no scalar value argument (`Click`, `Hover`,
/// `AssertVisible`).
fn value_key(action: Action) -> Option<&'static str> {
    match action {
        Action::Goto => Some("url"),
        Action::Fill => Some("text"),
        Action::Select => Some("values"),
        Action::Press => Some("key"),
        Action::AssertText => Some("text"),
        // @playwright/mcp 0.0.82 `browser_verify_value` takes `value`.
        Action::AssertValue => Some("value"),
        Action::Click | Action::Hover | Action::AssertVisible => None,
    }
}

/// The `browser_type` argument that presses Enter after the text.
const SUBMIT_ARG: &str = "submit";

/// Reverse of recording: turn a saved [`Step`] into the MCP `tools/call`
/// `(name, arguments)` pair replay sends downstream.
///
/// `arguments` carries the step's `value` under [`value_key`] (when the
/// action has one) and, for any action where [`Action::needs_locator`] is
/// true, an `element` key holding the step's best-priority locator string.
/// Replay resolves that locator against a fresh snapshot itself — this
/// function never touches [`Step::ref_at_record`], which is diagnostic-only.
///
/// Errors if a locator-needing step has no locators (a `Step` that passed
/// [`validate`] should always have at least one, so this indicates the
/// caller built the `Step` by hand rather than through recording).
pub fn call_for(step: &Step) -> anyhow::Result<(String, Value)> {
    let mut args = serde_json::Map::new();

    if let Some(value) = &step.value
        && let Some(key) = value_key(step.action)
    {
        args.insert(key.to_string(), Value::String(value.clone()));
    }

    if step.action == Action::Fill && step.submit {
        args.insert(SUBMIT_ARG.to_string(), Value::Bool(true));
    }

    if step.action.needs_locator() {
        let locator = step.locators.first().ok_or_else(|| {
            anyhow::anyhow!(
                "step {} ({:?}) needs a locator but has none",
                step.step,
                step.action
            )
        })?;
        args.insert("element".to_string(), Value::String(locator.clone()));
    }

    Ok((step.action.tool_name().to_string(), Value::Object(args)))
}

/// One line of `actions.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Step {
    /// 1-based position in the run.
    pub step: u32,
    /// Human intent, ≥ 4 chars. Auto-filled from the snapshot when the agent
    /// didn't call `mur_intent` (then `intent_auto` is true).
    pub intent: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub intent_auto: bool,
    pub action: Action,
    /// URL for `goto`, text for `fill`/`press`/`select`, expected text for
    /// asserts. Secrets are stored as `{{secret:<site>/<KEY>}}` — never plain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// `fill` only: press Enter on the field after the text (`browser_type`
    /// with `submit`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub submit: bool,
    /// Priority-ordered locator candidates (see [`crate::locator`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locators: Vec<String>,
    /// Set by replay `--heal` when a new locator was prepended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub healed: bool,
    /// Index into `locators` that hit on the last replay.
    #[serde(default)]
    pub last_hit: usize,
    /// The `@ref` at record time. Debug only — replay must never use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_at_record: Option<String>,
}

/// Whole file: header + steps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Run {
    pub name: String,
    /// `test` or `automation`.
    pub mode: Mode,
    /// Site profile used (`profiles/<site>/`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub recorded_at: chrono::DateTime<chrono::Utc>,
    /// Optional human description; overrides the derived summary in listings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Free-form labels for `mur browser list --tag`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// When this recording was last replayed (feeds frecency).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replayed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// How many times this recording has been replayed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub replay_count: u32,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Actions that changed the page but are not in `steps`. Replaying around
    /// one would act on a page in the wrong state, so replay refuses the run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<MissingStep>,
}

/// An action that worked while recording but could not be kept as a [`Step`].
/// It never holds the value: that may be a password.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MissingStep {
    /// The recorded step it came after; 0 when it came first.
    pub after_step: u32,
    /// The Playwright tool. Older recordings hold the action (`press`).
    pub action: String,
    pub reason: String,
}

impl Run {
    /// Error when an action is missing from the recording: neither replay nor
    /// an exported spec can do what the recording did.
    pub fn ensure_complete(&self) -> anyhow::Result<()> {
        let Some(gap) = self.missing.first() else {
            return Ok(());
        };
        anyhow::bail!(
            "run {:?} is incomplete: {} after step {} was not recorded ({}); record it again",
            self.name,
            gap.action,
            gap.after_step,
            gap.reason
        )
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Test,
    Automation,
    /// Interactive session driven by an agent behind the egress proxy
    /// (live-mode design). Never replayed; heal does not apply.
    Live,
}

impl std::str::FromStr for Mode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "test" => Ok(Mode::Test),
            "automation" => Ok(Mode::Automation),
            "live" => Ok(Mode::Live),
            other => anyhow::bail!("mode must be test|automation|live, got {other:?}"),
        }
    }
}

/// Placeholder shape produced by `mur_secret`.
pub const SECRET_PLACEHOLDER_PREFIX: &str = "{{secret:";

pub fn is_secret_placeholder(s: &str) -> bool {
    s.starts_with(SECRET_PLACEHOLDER_PREFIX) && s.ends_with("}}")
}

/// Heuristic from SPEC §3.2: len ≥ 12 and has lower + upper + digit.
pub fn looks_high_entropy(s: &str) -> bool {
    s.chars().count() >= 12
        && s.chars().any(|c| c.is_ascii_lowercase())
        && s.chars().any(|c| c.is_ascii_uppercase())
        && s.chars().any(|c| c.is_ascii_digit())
}

/// Validate one step before it may be written. `in_password_field` is the
/// page's own answer (see `password::is_sensitive`): `true` when the value is,
/// or may be, a password.
///
/// Unstable locators are **pruned** here (via [`crate::locator::is_stable`]);
/// the caller gets back the cleaned step or a [`Reject`].
pub fn validate(mut step: Step, in_password_field: bool) -> Result<Step, Reject> {
    if step.action.needs_locator() {
        step.locators.retain(|l| crate::locator::is_stable(l));
        if step.locators.is_empty() {
            return Err(Reject::NoLocator);
        }
        // Replay sends `{ role, accessibleName }` for this action, which only a
        // role locator can supply.
        if step.action == Action::AssertVisible
            && !step.locators.iter().any(|l| {
                matches!(
                    crate::locator::Locator::parse(l),
                    Ok(crate::locator::Locator::Role { .. })
                )
            })
        {
            return Err(Reject::NoRoleLocator);
        }
    }
    if step.intent.chars().count() < 4 {
        return Err(Reject::IntentTooShort);
    }
    // One character cannot be masked: replay would press the placeholder.
    if step.action == Action::Press && in_password_field {
        return Err(Reject::PasswordKey);
    }
    if step.action == Action::Fill
        && in_password_field
        && let Some(v) = &step.value
        && !is_secret_placeholder(v)
        && looks_high_entropy(v)
    {
        return Err(Reject::RawSecret);
    }
    Ok(step)
}

/// Serialize a run to YAML (the on-disk form).
pub fn to_yaml(run: &Run) -> anyhow::Result<String> {
    Ok(serde_yaml::to_string(run)?)
}

/// Parse `actions.yaml`.
pub fn from_yaml(s: &str) -> anyhow::Result<Run> {
    Ok(serde_yaml::from_str(s)?)
}

/// JSON Schema for `actions.yaml` — exported by `mur browser show --schema`.
pub fn json_schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Run)).unwrap_or_default()
}

/// Recording state owned by the MCP proxy for one `mur browser record` run.
///
/// It intercepts successful Playwright actions and persists only validated
/// steps.  The hook deliberately records on the response path: a failed click
/// must not become a replayable action.
#[derive(Debug)]
pub struct RecordHook {
    run: Run,
    /// `mur_intent` applies to exactly the next recorded action.
    pending_intent: Option<String>,
    actions_path: Option<PathBuf>,
    /// Most recent Playwright accessibility snapshot. It is only an in-memory
    /// recording aid: refs from it never reach `actions.yaml` as locators.
    snapshot: Vec<SnapshotNode>,
    /// Ids of requests in flight whose text must not be written down.
    sensitive: HashSet<String>,
    #[cfg(test)]
    fail_saves: bool,
}

impl RecordHook {
    /// Start recording into an empty or pre-existing run.  This constructor is
    /// useful for tests; production uses [`Self::with_actions_path`].
    pub fn new(run: Run) -> Self {
        Self {
            run,
            pending_intent: None,
            actions_path: None,
            snapshot: Vec::new(),
            sensitive: HashSet::new(),
            #[cfg(test)]
            fail_saves: false,
        }
    }

    /// Record to `actions.yaml`, creating its parent directory on the first
    /// successful action.
    pub fn with_actions_path(run: Run, actions_path: PathBuf) -> Self {
        Self {
            run,
            pending_intent: None,
            actions_path: Some(actions_path),
            snapshot: Vec::new(),
            sensitive: HashSet::new(),
            #[cfg(test)]
            fail_saves: false,
        }
    }

    /// The run accumulated so far.
    pub fn run(&self) -> &Run {
        &self.run
    }

    fn intent_for_next_step(&mut self, fallback: &str) -> (String, bool) {
        match self.pending_intent.take() {
            Some(intent) if intent.chars().count() >= 4 => (intent, false),
            _ => (fallback.to_string(), true),
        }
    }

    /// Write down that `tool` changed the page but is not in the steps.
    fn mark_missing(&mut self, tool: &str, why: &Reject) -> Result<(), Reject> {
        self.run.missing.push(MissingStep {
            after_step: self.run.steps.len() as u32,
            action: tool.to_owned(),
            reason: why.to_string(),
        });
        self.save()
    }

    fn action_for(req: &Request) -> Option<Action> {
        match req.tool_name()? {
            "browser_navigate" => Some(Action::Goto),
            "browser_click" => Some(Action::Click),
            "browser_type" | "browser_fill" => Some(Action::Fill),
            "browser_select_option" => Some(Action::Select),
            "browser_press_key" => Some(Action::Press),
            "browser_hover" => Some(Action::Hover),
            "browser_verify_element_visible" => Some(Action::AssertVisible),
            "browser_verify_text_visible" | "browser_verify_element_text" => {
                Some(Action::AssertText)
            }
            "browser_verify_value" | "browser_verify_element_value" => Some(Action::AssertValue),
            _ => None,
        }
    }

    fn value_for(action: Action, args: Option<&Value>) -> Option<String> {
        let key = value_key(action)?;
        // `browser_select_option` sends `values: ["M"]`; keep the first entry.
        match args?.get(key)? {
            Value::String(s) => Some(s.clone()),
            Value::Array(items) => items.first().and_then(Value::as_str).map(ToOwned::to_owned),
            _ => None,
        }
    }

    fn locator_for(&self, req: &Request) -> Vec<String> {
        let Some(args) = req.tool_args() else {
            return Vec::new();
        };
        // Prefer candidates derived from the current a11y snapshot. A recorded
        // ref is diagnostic-only; it is resolved here while it is still valid.
        if let Some(reference) = args
            .get("ref")
            .or_else(|| args.get("target"))
            .and_then(Value::as_str)
            && self.snapshot_has_ref(reference)
        {
            // The target is known. An empty list means every candidate was
            // ambiguous, and that verdict is final: falling back to the element
            // description would re-admit a locator replay resolves to another
            // node. `validate` turns the empty list into `NoLocator`.
            return candidates_for_ref(reference, &self.snapshot);
        }
        // `browser_verify_element_visible` (0.0.82) addresses the element by
        // `{ role, accessibleName }` instead of a ref. Reuse the snapshot
        // node's full candidate list when it matches, so testid/text
        // fallbacks survive; otherwise the role locator alone.
        if let Some(role) = args
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            let name = args
                .get("accessibleName")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let mut nodes = self
                .snapshot
                .iter()
                .filter(|n| n.role == role && n.name == name);
            match (nodes.next(), nodes.next()) {
                // Exactly one node: its candidates are already unique.
                (Some(node), None) => return candidates_for_ref(&node.reference, &self.snapshot),
                // Several nodes share role and name: nothing pins the one the
                // agent meant, so record nothing rather than guess.
                (Some(_), Some(_)) => return Vec::new(),
                (None, _) => {}
            }
            let locator = Locator::Role {
                role: role.to_owned(),
                name: (!name.is_empty()).then(|| name.to_owned()),
            };
            return self.unique_or_unchecked(locator);
        }
        // A human-readable MCP element description is a conservative fallback
        // when no snapshot has been observed yet.
        args.get("element")
            .or_else(|| args.get("description"))
            .or_else(|| args.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| self.unique_or_unchecked(Locator::Text(s.to_owned())))
            .unwrap_or_default()
    }

    /// Locators for the element `req` acted on. A unique snapshot locator wins
    /// because heal can work with it. Otherwise the locator Playwright echoed:
    /// it names the element that was really used, which the agent's own
    /// description does not.
    fn locators_for(&self, action: Action, req: &Request, reply: &str) -> Vec<String> {
        let own = self.locator_for(req);
        let from_snapshot = req
            .tool_args()
            .and_then(|a| a.get("ref").or_else(|| a.get("target")))
            .and_then(Value::as_str)
            .is_some_and(|reference| self.snapshot_has_ref(reference));
        // `assert_visible` replays by role and name only.
        if action == Action::AssertVisible || (from_snapshot && !own.is_empty()) {
            return own;
        }
        match echo::target_expr(reply) {
            Some(expr) => vec![Locator::Playwright(expr.to_owned()).to_string_canonical()],
            None => own,
        }
    }

    fn snapshot_has_ref(&self, reference: &str) -> bool {
        let reference = reference.trim_start_matches('@');
        self.snapshot
            .iter()
            .any(|node| node.reference.trim_start_matches('@') == reference)
    }

    /// A fallback locator built from tool arguments. It is dropped only when
    /// the snapshot proves it ambiguous (two or more nodes). Zero matches means
    /// the snapshot cannot judge it (none observed yet, or stale after a
    /// navigation), so it passes through unchecked as before.
    fn unique_or_unchecked(&self, locator: Locator) -> Vec<String> {
        if match_count(&locator, &self.snapshot) < 2 {
            vec![locator.to_string_canonical()]
        } else {
            Vec::new()
        }
    }

    fn cache_snapshot_response(&mut self, req: &Request, resp: &Value) {
        if req.tool_name() != Some("browser_snapshot") || resp.get("error").is_some() {
            return;
        }
        let text = reply_text(resp);
        if !text.is_empty() {
            self.snapshot = parse_snapshot(&text);
        }
    }

    /// Record an action that worked. `reply` is the text Playwright answered
    /// with; `sensitive` means its value must not be written down.
    fn record_success(
        &mut self,
        req: &Request,
        reply: &str,
        sensitive: bool,
    ) -> std::result::Result<(), Reject> {
        let Some(action) = Self::action_for(req) else {
            return Ok(());
        };
        let fallback = match action {
            Action::Goto => "前往指定網址",
            Action::Click => "點擊目標元素",
            Action::Fill => "輸入欄位內容",
            Action::Select => "選取下拉選項",
            Action::Press => "按下鍵盤按鍵",
            Action::Hover => "滑過目標元素",
            Action::AssertVisible => "確認目標元素可見",
            Action::AssertText => "確認目標文字",
            Action::AssertValue => "確認欄位值",
        };
        let (intent, intent_auto) = self.intent_for_next_step(fallback);
        if self.is_replayable() && coverage::loses_arguments(action, req) {
            return Err(Reject::UnsupportedArgs);
        }
        let args = req.tool_args();
        let mut value = Self::value_for(action, args);
        if sensitive && value.as_deref().is_some_and(|v| !is_secret_placeholder(v)) {
            let site = self.run.profile.as_deref().unwrap_or(&self.run.name);
            value = Some(password::placeholder(site));
        }
        let mut step = Step {
            step: self.run.steps.len() as u32 + 1,
            intent,
            intent_auto,
            action,
            value,
            submit: coverage::submits(action, req),
            locators: if action.needs_locator() {
                self.locators_for(action, req, reply)
            } else {
                Vec::new()
            },
            healed: false,
            last_hit: 0,
            ref_at_record: args
                .and_then(|a| a.get("ref").or_else(|| a.get("target")))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        };
        step = validate(step, sensitive)?;
        let (number, action, locator) = (
            step.step,
            step.action,
            step.locators.first().cloned().unwrap_or_default(),
        );
        self.run.steps.push(step);
        // Losing the recording silently would be worse than a note.
        self.save()?;
        tracing::info!(step = number, action = ?action, locator = %locator, "recorded step");
        Ok(())
    }
}

impl Hook for RecordHook {
    async fn on_request(&mut self, req: Request, down: &Downstream) -> Decision {
        match req.tool_name() {
            Some("mur_intent") => {
                let text = req
                    .tool_args()
                    .and_then(|a| a.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if text.chars().count() < 4 {
                    return Decision::Reject {
                        code: -32602,
                        message: "intent too short (need ≥ 4 chars)".into(),
                    };
                }
                self.pending_intent = Some(text.to_string());
                Decision::Reply(serde_json::json!({"queued": true}))
            }
            Some("browser_storage_state") | Some("browser_set_storage_state") => Decision::Reject {
                code: -32000,
                message: "use mur browser auth".into(),
            },
            Some("browser_start_recording") | Some("browser_stop_recording") => Decision::Reject {
                code: -32000,
                message: "Playwright recording is disabled; MUR records actions safely".into(),
            },
            _ => {
                if let Some(message) = self.refuse_up_front(&req) {
                    return Decision::Reject {
                        code: -32000,
                        message,
                    };
                }
                if let (Some(action), Some(id)) = (Self::action_for(&req), &req.id)
                    && password::is_sensitive(action, &req, down).await
                {
                    self.sensitive.insert(id.to_string());
                }
                Decision::Forward(req)
            }
        }
    }

    async fn on_response(&mut self, req: &Request, resp: Value, _down: &Downstream) -> Value {
        self.note_result(req, resp)
    }

    fn extra_tools(&self) -> Vec<Value> {
        vec![serde_json::json!({
            "name": "mur_intent",
            "description": "Set the human intent for the next recorded browser action.",
            "inputSchema": {
                "type": "object",
                "properties": {"text": {"type": "string", "minLength": 4}},
                "required": ["text"]
            }
        })]
    }
}

impl RecordHook {
    /// A live session is never replayed, so a gap in it does not matter.
    fn is_replayable(&self) -> bool {
        self.run.mode != Mode::Live
    }

    fn refuse_up_front(&self, req: &Request) -> Option<String> {
        self.is_replayable().then(|| coverage::refusal(req))?
    }

    /// Account for a tool that worked but has no [`Action`].
    fn note_unrecorded(&mut self, req: &Request, resp: &mut Value) {
        let (why, gap) = match coverage::of_unrecorded(req) {
            _ if !self.is_replayable() => return,
            Coverage::Whole => return,
            Coverage::Note(why) => (why, false),
            Coverage::Gap(why) => (why, true),
        };
        let tool = req.tool_name().unwrap_or("");
        tracing::warn!(tool, reason = %why, gap, "step not recorded");
        if gap {
            // The intent described this action, not the next one.
            self.pending_intent = None;
        }
        add_note(resp, &why, gap);
        if gap && let Err(unsaved) = self.mark_missing(tool, &why) {
            add_save_note(resp, &unsaved);
        }
    }

    /// Account for a tool that failed but may have changed the page first.
    fn note_unfinished(&mut self, req: &Request, resp: &mut Value) {
        if !self.is_replayable() || !coverage::may_be_half_done(req, &reply_text(resp)) {
            return;
        }
        // The intent described this action, not the next one.
        self.pending_intent = None;
        add_unfinished_note(resp);
        let tool = req.tool_name().unwrap_or("");
        if let Err(unsaved) = self.mark_missing(tool, &Reject::Unfinished) {
            add_save_note(resp, &unsaved);
        }
    }

    /// Record `req` if its response says it worked, and return the response
    /// the agent gets.
    fn note_result(&mut self, req: &Request, mut resp: Value) -> Value {
        let sensitive = req
            .id
            .as_ref()
            .is_some_and(|id| self.sensitive.remove(&id.to_string()));
        // MCP tool failures are encoded as a successful JSON-RPC response with
        // `result.isError: true`. Recording one would make a run claim that an
        // action succeeded when Playwright rejected it.
        if resp.get("error").is_some()
            || resp
                .get("result")
                .and_then(|result| result.get("isError"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            tracing::warn!(
                tool = req.tool_name().unwrap_or(""),
                "action failed downstream; step not recorded"
            );
            self.note_unfinished(req, &mut resp);
            return resp;
        }
        self.cache_snapshot_response(req, &resp);
        let Some(action) = Self::action_for(req) else {
            self.note_unrecorded(req, &mut resp);
            return resp;
        };
        if let Err(error) = self.record_success(req, &reply_text(&resp), sensitive) {
            tracing::warn!(
                tool = req.tool_name().unwrap_or(""),
                reason = %error,
                "step not recorded"
            );
            // A check changes nothing on the page, and a step that failed to
            // save is still in `steps`, so neither leaves a gap.
            let unsaved = matches!(error, Reject::NotSaved | Reject::StaleFile);
            let gap = !action.is_assert() && !unsaved;
            add_note(&mut resp, &error, gap);
            if gap && let Err(unsaved) = self.mark_missing(req.tool_name().unwrap_or(""), &error) {
                add_save_note(&mut resp, &unsaved);
            }
        }
        resp
    }
}

/// The text parts of a `tools/call` response.
fn reply_text(resp: &Value) -> String {
    resp.get("result")
        .and_then(|result| result.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests;
