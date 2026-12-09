//! Pure autocomplete logic for the `mur agent cli` completion menu: build the
//! candidate set for the current input and filter it. No TUI and no I/O on the
//! per-keystroke path — the two functions that read disk (`load_agent_skills`
//! and `MenuContext::load`) are called at startup and after a slash command,
//! never from `compute`.

mod commands;
mod context;
mod skills;

use commands::{
    RULE, args_for, build_args, build_top_level, channel_actions, is_followable, review_rows,
    rule_rows,
};
pub use skills::{load_agent_skills, matched_skill};

#[cfg(test)]
pub use commands::offers;
#[cfg(test)]
use {commands::COMMANDS, skills::skill_display_name};

/// Most rows shown before the menu scrolls (kept in sync with `ui.rs`).
pub const MAX_MENU_ROWS: usize = 8;

/// One selectable menu entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// What the menu shows in the left column (`/skill`, `list`, `create-pr`).
    pub display: String,
    /// Text that replaces the whole input line on accept (`/mcp `, `/mcp list `,
    /// `create-pr`).
    pub insert: String,
    /// Right-column description (may be empty).
    pub desc: String,
    /// True for a top-level command that has a subcommand layer — accepting it
    /// keeps the menu open and shows layer 2.
    pub has_children: bool,
}

/// The live menu: the filtered candidates plus the highlighted row.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletionState {
    pub items: Vec<Candidate>,
    pub selected: usize,
    /// True when this menu is the agent's suggested-reply chooser rather than
    /// the slash-command menu. The chooser renders each option with a blank
    /// spacer row so the choices don't crowd each other.
    pub spaced: bool,
    /// The row whose word is in force right now — the model the agent runs,
    /// the effort level that applies, the skin on screen — so a settings menu
    /// shows where you are before you move. `None` for action menus.
    pub current: Option<usize>,
}

/// The argument lists a menu row can come from, read from disk.
///
/// `compute` is pure, so everything it needs that lives in a file is gathered
/// here first. Rebuilt after every slash command (see `mod.rs`), which is what
/// keeps `/effort` honest after a `/model` switch: the levels are a property
/// of the model in force for this window, and that can change mid-session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MenuContext {
    /// Effort levels the model in force for this window accepts (its own
    /// `/model`, else the profile's), in the model's own order.
    /// Empty when the model takes no reasoning parameter at all.
    pub effort: Vec<String>,
    /// Registry aliases, each with the raw model id behind it.
    pub models: Vec<(String, String)>,
    /// Secret KEYs the agent already holds.
    pub secrets: Vec<String>,
    /// Agent-local note names, newest first, led by the literal `last`.
    pub notes: Vec<String>,
    /// The profile's `effort` and registry alias: the on-disk half of "what
    /// is in force" (`current_word`). `model_id` is the raw id `effort` was
    /// read from — the window's model, which is not always `model_ref`'s.
    pub profile_effort: Option<mur_common::llm::Effort>,
    pub model_id: String,
    pub model_ref: Option<String>,
    /// Recent channels as (handle typed at `/channels`, "id · turns · preview").
    pub channels: Vec<(String, String)>,
    /// Agent names as their directories are named — already canonical, so
    /// the menu never needs `canonicalize_agent_name`; that runs at send time.
    pub agents: Vec<String>,
    /// The `browser` skill is attached: `/browser --add` has nothing left to
    /// do, so its row is hidden (#2101).
    pub browser_attached: bool,
}

/// The session half of "what is in force": a `/effort` override or a `/skin`
/// switch never touches the profile, so `MenuContext::load` cannot see them.
#[derive(Debug, Clone, PartialEq)]
pub struct Current {
    pub session_effort: Option<mur_common::llm::Effort>,
    /// This window's `/model`, when it picked one.
    pub session_model: Option<String>,
    pub auto: bool,
    pub verbose: bool,
    pub skin: &'static str,
    /// `/channels` handle of the channel this pane is on: marked in force,
    /// and never offered a follow (the handler refuses to follow it).
    pub active_channel: Option<String>,
    /// Short id of the channel being live-tailed; the `--stop`
    /// row only exists while this is set.
    pub following: Option<String>,
    /// P3b-§7.1: the open finding IDs while the ruling prompt waits; the
    /// only time `/rule` has rows.
    pub open_findings: Vec<String>,
}

impl Default for Current {
    fn default() -> Self {
        Self {
            session_effort: None,
            session_model: None,
            auto: false,
            verbose: false,
            skin: "ansi",
            active_channel: None,
            following: None,
            open_findings: Vec::new(),
        }
    }
}

/// Case-insensitive substring filter on the candidate word (display minus any
/// leading `/`).
fn filter(cands: Vec<Candidate>, query: &str) -> Vec<Candidate> {
    let q = query.to_lowercase();
    cands
        .into_iter()
        .filter(|c| {
            c.display
                .trim_start_matches('/')
                .to_lowercase()
                .contains(&q)
        })
        .collect()
}

/// The word in force for a settings command — the row `compute` marks.
/// Action commands (`/mcp add`, `/login`, …) have no such word.
fn current_word(cmd: &str, ctx: &MenuContext, cur: &Current) -> Option<String> {
    let on_off = |b: bool| Some(if b { "on" } else { "off" }.to_string());
    match cmd {
        "auto" => on_off(cur.auto),
        "verbose" => on_off(cur.verbose),
        "skin" => Some(cur.skin.to_string()),
        "channels" => cur.active_channel.clone(),
        "model" => cur.session_model.clone().or_else(|| ctx.model_ref.clone()),
        // Unset on both sides marks nothing: the API default is the model's
        // business, and a ✔ on a guess would be a lie.
        "effort" => {
            mur_common::llm::effective_effort(cur.session_effort, ctx.profile_effort, &ctx.model_id)
                .0
                .map(|e| e.as_str().to_string())
        }
        _ => None,
    }
}

/// Derive the completion menu from the current input. Returns `None` when the
/// input is not in a slash context or nothing matches (menu closed).
pub fn compute(
    input: &str,
    skills: &[Candidate],
    ctx: &MenuContext,
    cur: &Current,
) -> Option<CompletionState> {
    // ponytail: slash commands are single-line; a multiline composer has no menu.
    if input.contains('\n') {
        return None;
    }
    let after = input.trim_start().strip_prefix('/')?;
    let (items, current) = match after.split_once(char::is_whitespace) {
        // Still typing the command word.
        None => (filter(build_top_level(skills, ctx, cur), after), None),
        // Command word complete → maybe an argument layer.
        Some(("review", rest)) => (review_rows(input, rest, ctx), None),
        Some((RULE, rest)) => (rule_rows(input, rest, cur), None),
        Some((cmd, rest)) => {
            // A second whitespace means we're typing an arg past layer 2 —
            // only a recent channel row has a third layer.
            if let Some((arg, tail)) = rest.trim_start().split_once(char::is_whitespace) {
                let tail = tail.trim_start();
                if cmd != "channels"
                    || !is_followable(ctx, cur, arg)
                    || tail.contains(char::is_whitespace)
                {
                    return None;
                }
                let items = filter(channel_actions(arg), tail);
                return (!items.is_empty()).then_some(CompletionState {
                    items,
                    selected: 0,
                    spaced: false,
                    current: None,
                });
            }
            let args = args_for(cmd)?;
            let items = filter(build_args(cmd, args, ctx, cur), rest.trim_start());
            // Looked up AFTER the filter so the index is into the rows shown.
            let current =
                current_word(cmd, ctx, cur).and_then(|w| items.iter().position(|c| c.display == w));
            (items, current)
        }
    };
    if items.is_empty() {
        return None;
    }
    Some(CompletionState {
        items,
        selected: 0,
        spaced: false,
        current,
    })
}

#[cfg(test)]
mod tests;
