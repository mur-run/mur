use super::*;

/// `/review` rows: agent names, but only while the word being typed is the
/// value of `--main` / `--reviewer` in the flag run. `resume`, a task word,
/// `--`, `--auto` or an unknown flag ends the run — the same grammar as
/// `review/args.rs`, which rejects a value that looks like a flag.
pub(super) fn review_rows(input: &str, rest: &str, ctx: &MenuContext) -> Vec<Candidate> {
    use crate::cmd::fleet::review::constants::{
        REVIEW_FLAG_BUDGET, REVIEW_FLAG_DEADLINE, REVIEW_FLAG_MAIN, REVIEW_FLAG_REVIEWER,
    };
    let word = rest.rsplit(char::is_whitespace).next().unwrap_or("");
    let head = &rest[..rest.len() - word.len()];
    let mut value_of = None;
    for w in head.split_whitespace() {
        value_of = match (value_of, w) {
            (Some(_), _) => None,
            (None, REVIEW_FLAG_MAIN | REVIEW_FLAG_REVIEWER) => Some(true),
            (None, REVIEW_FLAG_DEADLINE | REVIEW_FLAG_BUDGET) => Some(false),
            _ => return Vec::new(),
        };
    }
    if value_of != Some(true) || word.starts_with('-') {
        return Vec::new();
    }
    let line = &input[..input.len() - word.len()];
    let rows = ctx.agents.iter().map(|name| Candidate {
        display: name.clone(),
        insert: format!("{line}{name} "),
        desc: String::new(),
        has_children: false,
    });
    filter(rows.collect(), word)
}

pub(super) const RULE: &str = "rule";

/// `/rule drop|fix <id>` rows (P3b-§7.1): the open finding IDs, offered only
/// as the word after the decision and only while a ruling is awaited.
pub(super) fn rule_rows(input: &str, rest: &str, cur: &Current) -> Vec<Candidate> {
    use crate::cmd::fleet::review::constants::{RULE_DECISION_DROP, RULE_DECISION_FIX};
    let word = rest.rsplit(char::is_whitespace).next().unwrap_or("");
    let head: Vec<&str> = rest[..rest.len() - word.len()].split_whitespace().collect();
    if !matches!(head.as_slice(), [RULE_DECISION_DROP | RULE_DECISION_FIX]) {
        return Vec::new();
    }
    let line = &input[..input.len() - word.len()];
    let rows = cur.open_findings.iter().map(|id| Candidate {
        display: id.clone(),
        insert: format!("{line}{id} "),
        desc: String::new(),
        has_children: false,
    });
    filter(rows.collect(), word)
}

/// Where a command's second-layer rows come from.
///
/// The static-list version of this field is what made `/effort` unrepresentable:
/// its levels are a property of the agent's model, so there was no literal list
/// to write and the command was left out of the menu entirely.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Args {
    /// No second layer.
    None,
    /// Literal words, each with a description for the right-hand column.
    Fixed(&'static [(&'static str, &'static str)]),
    /// `MenuContext::effort` — the levels THIS agent's model accepts, plus
    /// `--clear` while this window holds its own.
    Effort,
    /// `MenuContext::models` — registry aliases, plus `--clear` while this
    /// window holds its own.
    Model,
    /// `MenuContext::secrets` — KEYs already held, plus `--delete`.
    Secret,
    /// `MenuContext::notes` — agent-local note names, plus `last`.
    Note,
    /// `list`, then `MenuContext::channels` to switch to, then `--stop` while following.
    Channels,
    /// `MenuContext::agents`, offered only where `/review` expects an agent
    /// name: after `--main` / `--reviewer`. Never a fixed layer 2.
    ReviewAgents,
    /// `BROWSER_MODES`, minus `--add` once `MenuContext::browser_attached`.
    Browser,
}

/// The row that drops this window's own `/model` / `/effort`.
pub(super) const CLEAR_ROW: &str = "--clear";
const CLEAR_MODEL_DESC: &str = "back to the agent's model";
const CLEAR_EFFORT_DESC: &str = "back to the agent's effort";

const ON_OFF: &[(&str, &str)] = &[("on", "enable"), ("off", "disable")];
use super::super::theme::SKIN_CHOICES;
const MCP_SUBS: &[(&str, &str)] = &[
    ("list", "servers this agent has"),
    ("add", "add a stdio server"),
    ("remove", "remove a server"),
    ("add-remote", "add a Streamable HTTP server"),
    ("login", "authenticate a remote server"),
    ("registry-add", "add from the MCP registry"),
];
const SKILL_SUBS: &[(&str, &str)] = &[
    ("list", "skills this agent has"),
    ("add", "install a skill"),
    ("remove", "uninstall a skill"),
];
const BROWSER_ADD: &str = "--add";
const BROWSER_MODES: &[(&str, &str)] = &[
    (BROWSER_ADD, "attach the browser skill to this agent"),
    ("auth", "log in once, keep an encrypted profile"),
    (
        "testing",
        "record/replay an end-to-end test (--profile <site>: as a saved login)",
    ),
    (
        "automation",
        "run a repeatable browser task (--profile <site>: as a saved login)",
    ),
    ("list", "recorded runs, e.g. list deepseek --tag daily"),
    (
        "live",
        "add hosts this agent may reach, e.g. live shop.example.com (--replace: only these)",
    ),
    (
        "allow",
        "let the browser reach one more host (--session: this run only)",
    ),
    (
        "status",
        "who may reach what: the agent and every MCP server",
    ),
];
/// `/search` takes free text, so the menu can only teach the flags — the
/// query itself is typed, not completed.
const SEARCH_FLAGS: &[(&str, &str)] = &[
    ("--all", "search every indexed project"),
    ("--limit", "cap the number of hits"),
    ("--lines", "preview lines per hit (default 3)"),
    ("--expand", "show full content for hit ids, e.g. 3,7"),
    ("--send", "send the results to the agent"),
];

const DEEP_RESEARCH_SUBS: &[(&str, &str)] = &[
    // `ask` is offered even though bare text works without it: the menu is
    // the only place a user learns the verb exists, and a menu that lists
    // only status/stop/setup reads as "asking is not one of the options".
    ("ask", "research a question"),
    ("status", "show the fleet panel"),
    ("stop", "write the kill-switch"),
    ("pause", "checkpoint the run at the next step"),
    ("resume", "continue a paused run in the background"),
    ("setup", "how to run the wizard"),
];
const PANEL_TABS: &[(&str, &str)] = &[
    ("information", ""),
    ("activities", ""),
    ("preview", ""),
    ("notifications", ""),
    ("schedule", ""),
    ("stream", ""),
];
const JOBS_SUBS: &[(&str, &str)] = &[
    ("fg", "bring a background job to the foreground"),
    ("kill", "stop a background job"),
];
/// Commands whose bare form does something on its own (`/deep-research` is
/// status, `/jobs` lists), so Enter sends them instead of opening layer 2;
/// a manually typed trailing space still opens it.
const BARE_SENDABLE: &[&str] = &["deep-research", "jobs"];
const LOGIN_PROVIDERS: &[(&str, &str)] = &[
    ("anthropic", "Claude subscription"),
    ("chatgpt", "ChatGPT subscription"),
];
const CHANNELS_LIST: (&str, &str) = ("list", "show recent channels");
const CHANNELS_STOP: &str = "--stop";
/// Layer 3 under a channel row: (word, suffix appended to the handle, desc).
const CHANNEL_ACTIONS: &[(&str, &str, &str)] = &[
    ("switch", "", "make this the active channel"),
    ("--follow", " --follow", "live-tail this channel"),
];

/// Built-in commands: (word without slash, description, argument source).
/// `exit` is omitted as a duplicate of `quit`.
///
/// Every command the parser accepts must appear here — the guard test
/// `every_command_is_parsed_documented_and_offered` in `mod.rs` enforces it.
pub(super) const COMMANDS: &[(&str, &str, Args)] = &[
    (
        "approve",
        "approve a background turn's waiting call (no id: the one here)",
        Args::None,
    ),
    ("auto", "session-wide auto-approval", Args::Fixed(ON_OFF)),
    (
        "background",
        "move the running !command to the background (same as /bg)",
        Args::None,
    ),
    (
        "bg",
        "move the running !command to the background",
        Args::None,
    ),
    (
        "browser",
        "browser skill hub — auth, testing, automation, live",
        Args::Browser,
    ),
    ("cancel", "cancel a queued or running fleet job", Args::None),
    ("card", "show this agent's card", Args::None),
    (
        "channels",
        "list, switch, or follow channels",
        Args::Channels,
    ),
    ("clear", "start a new conversation", Args::None),
    (
        "deep-research",
        "run the research fleet, or show its status",
        Args::Fixed(DEEP_RESEARCH_SUBS),
    ),
    (
        "deny",
        "deny a background turn's waiting call (no id: the one here)",
        Args::None,
    ),
    ("effort", "reasoning effort for this model", Args::Effort),
    ("forget", "drop an agent-local memory", Args::Note),
    ("help", "show the command cheatsheet", Args::None),
    (
        "instruct",
        "add a permanent instruction (every turn)",
        Args::None,
    ),
    (
        "instruct-edit",
        "rewrite a permanent instruction",
        Args::Note,
    ),
    (
        "jobs",
        "list background jobs, or view one's output",
        Args::Fixed(JOBS_SUBS),
    ),
    (
        "login",
        "OAuth health / re-authenticate",
        Args::Fixed(LOGIN_PROVIDERS),
    ),
    ("mcp", "manage MCP servers", Args::Fixed(MCP_SUBS)),
    ("memories", "list this agent's memories", Args::None),
    ("model", "list or hot-switch the model", Args::Model),
    (
        "monitor",
        "list durable monitors that want attention",
        Args::None,
    ),
    ("open", "what is still outstanding", Args::None),
    (
        "panel",
        "companion window (MUR Hub)",
        Args::Fixed(PANEL_TABS),
    ),
    ("pin", "make a memory a permanent instruction", Args::Note),
    ("quit", "exit the chat", Args::None),
    ("remember", "save an agent-local memory", Args::None),
    (
        "review",
        "main/reviewer loop in this pane",
        Args::ReviewAgents,
    ),
    (
        "secret",
        "hand the agent a credential (hidden input)",
        Args::Secret,
    ),
    (
        "search",
        "search indexed project code",
        Args::Fixed(SEARCH_FLAGS),
    ),
    ("sessions", "list past sessions", Args::None),
    ("ssh", "set up SSH access (card)", Args::None),
    ("skill", "manage agent skills", Args::Fixed(SKILL_SUBS)),
    ("skin", "switch theme", Args::Fixed(SKIN_CHOICES)),
    (
        "unpin",
        "make an instruction remembered-when-relevant",
        Args::Note,
    ),
    ("verbose", "expand tool cards", Args::Fixed(ON_OFF)),
];

/// Does the completion menu offer this command word? The guard test in
/// `mod.rs` uses it to tie the menu to the parser and to `HELP`.
///
/// Test-only on purpose: nothing in production asks this question, and the
/// `mur` binary target compiles these modules too, so an unconditional `pub fn`
/// here is dead code under `-D warnings`.
#[cfg(test)]
pub fn offers(word: &str) -> bool {
    COMMANDS.iter().any(|(w, _, _)| *w == word)
}

/// The argument source for `cmd` (without leading slash), or `None` if `cmd`
/// is unknown.
pub(super) fn args_for(cmd: &str) -> Option<Args> {
    COMMANDS
        .iter()
        .find(|(w, _, _)| *w == cmd)
        .map(|(_, _, a)| *a)
}

/// Layer-2 candidates for a command word, resolved against `ctx`.
pub(super) fn build_args(
    cmd: &str,
    args: Args,
    ctx: &MenuContext,
    cur: &Current,
) -> Vec<Candidate> {
    let rows: Vec<(String, String)> = match args {
        Args::None | Args::ReviewAgents => return Vec::new(),
        Args::Browser => BROWSER_MODES
            .iter()
            .filter(|(w, _)| !(ctx.browser_attached && *w == BROWSER_ADD))
            .map(|(w, d)| ((*w).to_string(), (*d).to_string()))
            .collect(),
        Args::Fixed(f) => f
            .iter()
            .map(|(w, d)| ((*w).to_string(), (*d).to_string()))
            .collect(),
        // No description column: any wording would be invented. Which level
        // is in force is `CompletionState::current`, computed with the
        // session override in hand, not a label written here from disk.
        Args::Effort => {
            let mut v: Vec<(String, String)> = ctx
                .effort
                .iter()
                .map(|l| (l.clone(), String::new()))
                .collect();
            // Only while this window holds its own choice: with none, there
            // is nothing to clear.
            if cur.session_effort.is_some() {
                v.push((CLEAR_ROW.to_string(), CLEAR_EFFORT_DESC.to_string()));
            }
            v
        }
        Args::Model => {
            let mut v = ctx.models.clone();
            if cur.session_model.is_some() {
                v.push((CLEAR_ROW.to_string(), CLEAR_MODEL_DESC.to_string()));
            }
            v
        }
        Args::Note => ctx
            .notes
            .iter()
            .map(|n| (n.clone(), String::new()))
            .collect(),
        Args::Channels => {
            let row = |(w, d): (&str, &str)| (w.to_string(), d.to_string());
            let mut v = vec![row(CHANNELS_LIST)];
            v.extend(ctx.channels.iter().cloned());
            if let Some(tag) = &cur.following {
                v.push((CHANNELS_STOP.to_string(), format!("stop following {tag}")));
            }
            v
        }
        Args::Secret => {
            let mut v: Vec<(String, String)> = ctx
                .secrets
                .iter()
                .map(|k| (k.clone(), "already set — replaces it".to_string()))
                .collect();
            v.push(("--delete".to_string(), "revoke a credential".to_string()));
            v
        }
    };
    rows.into_iter()
        .map(|(word, desc)| Candidate {
            // A channel row opens its own switch/follow layer (`channel_actions`).
            has_children: matches!(args, Args::Channels) && is_followable(ctx, cur, &word),
            insert: format!("/{cmd} {word} "),
            display: word,
            desc,
        })
        .collect()
}

/// True when `word` is one of the recent-channel handles in the menu.
fn is_channel(ctx: &MenuContext, word: &str) -> bool {
    ctx.channels.iter().any(|(h, _)| h == word)
}

/// A recent channel other than the one this pane is on — only those get the
/// switch/follow layer, since following the active channel is refused.
pub(super) fn is_followable(ctx: &MenuContext, cur: &Current, word: &str) -> bool {
    is_channel(ctx, word) && cur.active_channel.as_deref() != Some(word)
}

/// Layer-3 candidates under a `/channels <handle>` row. Inserts carry no
/// trailing space: both are complete commands, so the menu closes on accept.
pub(super) fn channel_actions(handle: &str) -> Vec<Candidate> {
    CHANNEL_ACTIONS
        .iter()
        .map(|(word, suffix, desc)| Candidate {
            display: (*word).to_string(),
            insert: format!("/channels {handle}{suffix}"),
            desc: (*desc).to_string(),
            has_children: false,
        })
        .collect()
}

/// Top-level candidates: every built-in command plus the agent's skills.
///
/// `has_children` is derived from whether the command actually has rows to
/// show right now, not merely from its declared source: `/effort` on a model
/// that takes no reasoning parameter has an `Effort` source and no rows, and
/// promising a layer that never opens is worse than promising nothing.
pub(super) fn build_top_level(
    skills: &[Candidate],
    ctx: &MenuContext,
    cur: &Current,
) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = COMMANDS
        .iter()
        .map(|(word, desc, args)| Candidate {
            display: format!("/{word}"),
            insert: if BARE_SENDABLE.contains(word) {
                format!("/{word}")
            } else {
                format!("/{word} ")
            },
            desc: (*desc).to_string(),
            has_children: !BARE_SENDABLE.contains(word)
                && !build_args(word, *args, ctx, cur).is_empty(),
        })
        .collect();
    out.extend_from_slice(skills);
    out
}
