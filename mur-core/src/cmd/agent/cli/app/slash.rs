//! Slash-command parsing, moved out of `app/mod.rs` for CLAUDE.md §4's 800-line rule.
//! Pure movement: every item below is verbatim.

/// How the user named a channel on a `/channels` line.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum ChannelRef {
    /// The stable number from the listing (`/channels 2`).
    Ordinal(u64),
    /// A channel-id prefix (`/channels 01a0d420`, or `#12345678` to force id
    /// matching when the prefix is all digits).
    IdPrefix(String),
    /// A word that is neither. Kept rather than discarded so the user gets
    /// "no channel zzz" instead of a silent fall back to the plain listing,
    /// which reads as if the command worked.
    Malformed(String),
    /// `#N`: the channel numbered `N`, or failing that the id starting `N`.
    OrdinalOrId(u64),
}

/// Read one `/channels` argument as an ordinal or an id prefix. Bare digits
/// are an ordinal — ordinals are short and typed constantly, so they win the
/// ambiguity. `#N` is how the status bar prints an ordinal, so it is one too,
/// and falls back to an id prefix when no channel has that number (#3167). An
/// ordinal is never printed with a leading zero, so `#0…` is always an id.
pub fn parse_channel_ref(arg: &str) -> ChannelRef {
    if let Some(id) = arg.strip_prefix('#') {
        if id.is_empty() {
            return ChannelRef::Malformed(arg.to_string());
        }
        return match id.parse::<u64>() {
            Ok(n) if n != 0 && n.to_string() == id => ChannelRef::OrdinalOrId(n),
            _ => ChannelRef::IdPrefix(id.to_ascii_lowercase()),
        };
    }
    if let Ok(n) = arg.parse::<u64>() {
        return ChannelRef::Ordinal(n);
    }
    // Hex, with or without the dashes of a whole id.
    if !arg.starts_with('-') && mur_channel::handle::handle_key(arg).is_some() {
        return ChannelRef::IdPrefix(arg.to_ascii_lowercase());
    }
    ChannelRef::Malformed(arg.to_string())
}

/// A parsed slash command.
#[derive(Debug, PartialEq, Eq)]
pub enum SlashCmd {
    Help,
    Clear,
    Card,
    Sessions,
    /// `/channels [N|<id-prefix>] [--follow] | --stop` — list channels, switch
    /// to one, live-tail it, or stop the tail (`--stop`; bare `--follow` is the
    /// older spelling of the same thing).
    ///
    /// Two ways to name a channel: the stable ordinal shown in the listing
    /// (`/channels 2`) or a channel-id prefix (`/channels 01a0d420`). Bare
    /// digits are always read as an ordinal; `#N` is an ordinal first and an id
    /// prefix when no channel has that number.
    Channels {
        target: Option<ChannelRef>,
        follow: bool,
    },
    /// `/auto [on|off]` — toggle (None) or set session-wide auto-approval.
    Auto(Option<bool>),
    /// `/verbose [on|off]` — toggle (None) or set expanded tool-card rendering.
    Verbose(Option<bool>),
    /// `/mcp [list|add|remove] …` — manage the agent's MCP servers.
    Mcp(Vec<String>),
    /// `/skill [list|add|remove] …` — manage the agent's skills.
    Skill(Vec<String>),
    /// `/remember [--kind rule|fact] <text>` — save an agent-local memory note
    /// as **remembered information** (BestEffort): used when relevant.
    Remember(Vec<String>),
    /// `/instruct [--kind rule|fact] <text>` — save an agent-local memory as a
    /// **permanent instruction** (Required): added to the context every turn.
    ///
    /// Deliberately a separate command from `/remember` rather than a flag on
    /// it (plan §11): the contract level is always the user's explicit choice,
    /// so the system never has to guess whether text is a standing order.
    Instruct(Vec<String>),
    /// `/instruct-edit <name> <text>` — rewrite a permanent instruction.
    ///
    /// The only write that may deliberately overflow the budget, via an
    /// explicit "Save anyway" confirmation (plan §7).
    InstructEdit(Vec<String>),
    /// `/pin <name>` — make remembered information permanent. Rejected when it
    /// would not fit; the memory then stays BestEffort.
    Pin(Option<String>),
    /// `/unpin <name>` — make a permanent instruction remembered information
    /// ("Remember only when relevant"). Always confirmed: it drops an
    /// injection guarantee the user deliberately asked for.
    Unpin(Option<String>),
    /// `/memories` — list every note this agent can see, labeled by scope.
    Memories,
    /// `/forget <name|last>` — demote an agent-local note to Destroyed.
    Forget(Option<String>),
    /// `/skin [dark|light|mur]` — show or switch the active skin (persists to config).
    Skin(Option<String>),
    /// `/panel [tab] [target]` — open/drive the MUR Hub companion window.
    Panel(Vec<String>),
    /// `/browser [--add|auth|testing|automation]` — browser skill hub.
    /// `--add` attaches the skill to this agent (D6, reuses `/skill add`'s
    /// own `cmd_skill_add` path unmodified). A mode argument, once attached,
    /// is sent to the model directly as a turn — there is no `Unknown`
    /// fallthrough to `matched_skill` once this is a typed variant (D5).
    Browser(Vec<String>),
    /// `/open` — what is still outstanding, observed and reported kept apart.
    Open,
    /// `/deep-research [ask <question>|<question>|status|stop|pause|resume|setup]` — research
    /// fleet control. Aliased as `/research`; bare text is the question.
    DeepResearch(Vec<String>),
    /// `/cancel <fleet> <job-id>` — cancel a queued or running fleet job
    /// (`mur fleet cancel`, no prompt: typing it is the confirmation).
    Cancel(Vec<String>),
    /// `/search <query> [--all] [--limit N] [--send]` — search indexed project code.
    Search(Vec<String>),
    /// `/monitor` (or `/mon`) — list durable monitors (Task 13's `mur monitor
    /// list` rows), printed into the scrollback. Same handler as `Ctrl+T` /
    /// `Alt+M`.
    Monitor(Vec<String>),
    /// `/model [N|name [--save] | --clear]` — list registry models, or switch THIS
    /// window to one. `--save` also writes the profile.
    Model {
        pick: Option<String>,
        save: bool,
        /// `--clear`: drop this window's own choice (agent default again).
        clear: bool,
    },
    /// `/effort [level [--save] | --clear]` — list the levels this model accepts, or set
    /// one. Session-scoped unless `--save` also writes the profile.
    Effort {
        level: Option<String>,
        save: bool,
        /// `--clear`: drop this window's own choice (agent default again).
        clear: bool,
    },
    /// `/login [anthropic|chatgpt]` — show OAuth health, or repair one provider.
    /// Unrelated to `mur auth login`, which signs in to mur.run.
    Login(Option<String>),
    /// `/secret <KEY> [--delete]` — hand the agent a credential through a
    /// hidden prompt, or revoke one. Only the KEY is ever on this line: a
    /// value typed here would be in the composer, the history, and the
    /// channel, which is the whole thing this command exists to avoid.
    Secret {
        key: Option<String>,
        delete: bool,
    },
    /// `/review [--main <a> --reviewer <b> <task…> | resume <session>]` — host
    /// a main/reviewer loop in this pane. The raw rest of the line; the grammar
    /// is `review/args.rs`'s, so the parser here never second-guesses it.
    Review(String),
    /// `/ssh [host[:port] [user] | N]` — the SSH setup card; bare lists
    /// grants and pending requests.
    Ssh(Vec<String>),
    /// `/jobs` lists background jobs; `/jobs N` opens job N's output.
    Jobs(Option<u64>),
    /// `/jobs fg [N]` — bring job N (default: the latest) to the foreground.
    Fg(Option<u64>),
    /// `/bg` (or `/background`) — move the foreground `!cmd` into the background.
    Bg,
    /// `/jobs kill [N]` — stop job N (default: the latest).
    Kill(Option<u64>),
    /// `/approve [id]` / `/deny [id]` — answer an approval a background turn
    /// parked. No id: the one waiting in the channel in front, if only one.
    Approve {
        id: Option<String>,
        allow: bool,
    },
    /// A bare `/fg` or `/kill` typed out of shell habit. Nothing runs: it
    /// only names the `/jobs` form, so a stop is never one stray word away.
    JobsMoved {
        verb: String,
        id: Option<u64>,
    },
    Quit,
    Unknown(String),
}

/// A job number as people type it after reading `[2]` in a list: `2`,
/// `[2]` or `%2`. `Ok(None)` when absent, `Err` when not a number.
fn job_arg(w: Option<&str>) -> Result<Option<u64>, ()> {
    let Some(w) = w else { return Ok(None) };
    w.trim_start_matches(['[', '%'])
        .trim_end_matches(']')
        .parse()
        .map(Some)
        .map_err(|_| ())
}

/// `make(N)` for a valid job argument, else `Unknown(word)` so the usual
/// "unknown command" line answers a typo like `/jobs kill x`.
fn with_job_arg(word: &str, arg: Option<&str>, make: fn(Option<u64>) -> SlashCmd) -> SlashCmd {
    match job_arg(arg) {
        Ok(n) => make(n),
        Err(()) => SlashCmd::Unknown(word.to_string()),
    }
}

/// Shown when `/` is sent on its own. `parse_slash` reads it as
/// `Unknown("")`, which the generic "unknown command: /…" line rendered as
/// the confusing `unknown command: / — try /help`.
pub const BARE_SLASH_HINT: &str =
    "/ on its own is not a command — type a command name after it, or /help to list them";

/// True for a line that is only `/` (surrounding whitespace allowed).
pub fn is_bare_slash(line: &str) -> bool {
    matches!(parse_slash(line), Some(SlashCmd::Unknown(w)) if w.is_empty())
}

/// Parse a leading-slash command. Returns `None` for ordinary chat input.
pub fn parse_slash(line: &str) -> Option<SlashCmd> {
    let line = line.trim();
    let rest = line.strip_prefix('/')?;
    let mut words = rest.split_whitespace();
    let word = words.next().unwrap_or("");
    Some(match word {
        "help" | "h" | "?" => SlashCmd::Help,
        "clear" | "new" => SlashCmd::Clear,
        "card" => SlashCmd::Card,
        "sessions" | "ls" => SlashCmd::Sessions,
        "channels" | "chan" => {
            let args: Vec<&str> = words.collect();
            // `--stop` never starts a follow, so a target beside it is dropped
            // and it maps onto the existing "follow with no target" stop path.
            if args.contains(&"--stop") {
                return Some(SlashCmd::Channels {
                    target: None,
                    follow: true,
                });
            }
            SlashCmd::Channels {
                target: args
                    .iter()
                    // `list` is the menu's explicit spelling of bare `/channels`.
                    .find(|s| !s.starts_with('-') && **s != "list")
                    .map(|s| parse_channel_ref(s)),
                follow: args.iter().any(|s| *s == "--follow" || *s == "-f"),
            }
        }
        "model" => {
            let args: Vec<&str> = words.collect();
            SlashCmd::Model {
                pick: args
                    .iter()
                    .find(|s| !s.starts_with("--"))
                    .map(|s| (*s).to_string()),
                save: args.contains(&"--save"),
                clear: args.contains(&"--clear"),
            }
        }
        "effort" => {
            let args: Vec<&str> = words.collect();
            SlashCmd::Effort {
                level: args
                    .iter()
                    .find(|s| !s.starts_with("--"))
                    .map(|s| (*s).to_string()),
                save: args.contains(&"--save"),
                clear: args.contains(&"--clear"),
            }
        }
        "login" => SlashCmd::Login(words.next().map(str::to_string)),
        "secret" => {
            let args: Vec<&str> = words.collect();
            SlashCmd::Secret {
                key: args
                    .iter()
                    .find(|s| !s.starts_with("--"))
                    .map(|s| (*s).to_string()),
                delete: args.contains(&"--delete"),
            }
        }
        "auto" => SlashCmd::Auto(match words.next() {
            Some("on") => Some(true),
            Some("off") => Some(false),
            _ => None,
        }),
        "verbose" => SlashCmd::Verbose(match words.next() {
            Some("on") => Some(true),
            Some("off") => Some(false),
            _ => None,
        }),
        "mcp" => SlashCmd::Mcp(words.map(str::to_string).collect()),
        "skill" | "skills" => SlashCmd::Skill(words.map(str::to_string).collect()),
        "remember" => SlashCmd::Remember(words.map(str::to_string).collect()),
        "instruct" => SlashCmd::Instruct(words.map(str::to_string).collect()),
        "instruct-edit" => SlashCmd::InstructEdit(words.map(str::to_string).collect()),
        "pin" => SlashCmd::Pin(words.next().map(str::to_string)),
        "unpin" => SlashCmd::Unpin(words.next().map(str::to_string)),
        "memories" | "mem" => SlashCmd::Memories,
        "forget" => SlashCmd::Forget(words.next().map(str::to_string)),
        "skin" | "theme" => SlashCmd::Skin(words.next().map(str::to_string)),
        "panel" => SlashCmd::Panel(words.map(str::to_string).collect()),
        "browser" => SlashCmd::Browser(words.map(str::to_string).collect()),
        "cancel" => SlashCmd::Cancel(words.map(str::to_string).collect()),
        "deep-research" | "research" => SlashCmd::DeepResearch(words.map(str::to_string).collect()),
        "search" => SlashCmd::Search(words.map(str::to_string).collect()),
        "monitor" | "mon" => SlashCmd::Monitor(words.map(str::to_string).collect()),
        "open" | "todo" => SlashCmd::Open,
        "ssh" => SlashCmd::Ssh(words.map(str::to_string).collect()),
        // Raw rest of the line, inner spacing intact: the task text after `--`
        // is the user's, and `review/args.rs` owns the grammar.
        "review" => SlashCmd::Review(
            rest.trim_start()
                .strip_prefix(word)
                .unwrap_or("")
                .trim()
                .to_string(),
        ),
        "jobs" => match words.next() {
            Some(sub @ ("fg" | "kill")) => {
                let make = if sub == "fg" {
                    SlashCmd::Fg
                } else {
                    SlashCmd::Kill
                };
                with_job_arg(&format!("jobs {sub}"), words.next(), make)
            }
            arg => with_job_arg(word, arg, SlashCmd::Jobs),
        },
        "bg" | "background" => SlashCmd::Bg,
        "approve" | "deny" => SlashCmd::Approve {
            id: words.next().map(str::to_string),
            allow: word == "approve",
        },
        "fg" | "kill" => SlashCmd::JobsMoved {
            verb: word.to_string(),
            id: job_arg(words.next()).ok().flatten(),
        },
        "exit" | "quit" | "q" => SlashCmd::Quit,
        other => SlashCmd::Unknown(other.to_string()),
    })
}
