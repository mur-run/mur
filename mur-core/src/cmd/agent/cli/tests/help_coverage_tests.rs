//! `help_coverage_tests`, moved out of `cli/mod.rs` for CLAUDE.md §4's 800-line rule.
//! Pure movement: dedented one level, nothing else.
//!
//! #940: `/open` worked, the chat footer advertised it, and `/help` did not
//! list it — so the one place a user goes to learn the command surface was
//! the one place it was missing. A hand-maintained list of "documented"
//! names (the original fix here) can catch a name that is present but
//! wrong; it can never catch a command the list simply forgot to include —
//! which is exactly what let `/login` go unlisted despite being fully
//! wired up. `help_name` below replaces that list with a `match` over
//! `SlashCmd` itself, with no wildcard arm: adding a new variant to
//! `SlashCmd` fails this test build until it is given an explicit line
//! here. Same lever as `#[expect]` over `#[allow]` — "someone must
//! remember" becomes "the build stops."

use super::super::app::{SlashCmd, parse_slash};
use super::super::help_text;

/// Canonical `/name` for a `SlashCmd` variant that must show up in
/// `/help`, or `None` for a variant that legitimately has none.
/// `Unknown` (the parser's not-a-command fallback) is the only such
/// variant today. No `_` arm on purpose: a new `SlashCmd` variant must
/// get an explicit answer here before this module compiles.
fn help_name(cmd: &SlashCmd) -> Option<&'static str> {
    match cmd {
        SlashCmd::Help => Some("help"),
        SlashCmd::Clear => Some("clear"),
        SlashCmd::Card => Some("card"),
        SlashCmd::Sessions => Some("sessions"),
        SlashCmd::Channels { .. } => Some("channels"),
        SlashCmd::Auto(_) => Some("auto"),
        SlashCmd::Verbose(_) => Some("verbose"),
        SlashCmd::Mcp(_) => Some("mcp"),
        SlashCmd::Skill(_) => Some("skill"),
        SlashCmd::Remember(_) => Some("remember"),
        SlashCmd::Instruct(_) => Some("instruct"),
        SlashCmd::InstructEdit(_) => Some("instruct-edit"),
        SlashCmd::Pin(_) => Some("pin"),
        SlashCmd::Unpin(_) => Some("unpin"),
        SlashCmd::Memories => Some("memories"),
        SlashCmd::Forget(_) => Some("forget"),
        SlashCmd::Skin(_) => Some("skin"),
        SlashCmd::Panel(_) => Some("panel"),
        SlashCmd::Browser(_) => Some("browser"),
        SlashCmd::Open => Some("open"),
        SlashCmd::DeepResearch(_) => Some("deep-research"),
        SlashCmd::Cancel(_) => Some("cancel"),
        SlashCmd::Search(_) => Some("search"),
        SlashCmd::Monitor(_) => Some("monitor"),
        SlashCmd::Model { .. } => Some("model"),
        SlashCmd::Effort { .. } => Some("effort"),
        SlashCmd::Login(_) => Some("login"),
        SlashCmd::Secret { .. } => Some("secret"),
        SlashCmd::Ssh(_) => Some("ssh"),
        SlashCmd::Review(_) => Some("review"),
        SlashCmd::Jobs(_) => Some("jobs"),
        SlashCmd::Fg(_) => Some("jobs fg"),
        SlashCmd::Bg => Some("bg"),
        SlashCmd::Approve { allow: true, .. } => Some("approve"),
        SlashCmd::Approve { allow: false, .. } => Some("deny"),
        SlashCmd::Kill(_) => Some("jobs kill"),
        // Not a command: a pointer to `/jobs fg|kill` for shell habit.
        SlashCmd::JobsMoved { .. } => None,
        SlashCmd::Quit => Some("quit"),
        SlashCmd::Unknown(_) => None,
    }
}

/// One concrete instance per `SlashCmd` variant, to drive the round-trip
/// check below.
///
/// **This list is hand-maintained and nothing forces it to be complete.**
/// `help_name`'s match is exhaustive over the enum, so a new variant must
/// be *named* — but a variant absent from this list is silently never
/// checked. `Effort` was missing here for its whole life, which is exactly
/// why it reached users absent from `/help` and from the menu. Add the new
/// variant here when you add one to `SlashCmd`.
fn one_of_each() -> Vec<SlashCmd> {
    vec![
        SlashCmd::Help,
        SlashCmd::Clear,
        SlashCmd::Card,
        SlashCmd::Sessions,
        SlashCmd::Channels {
            target: None,
            follow: false,
        },
        SlashCmd::Auto(None),
        SlashCmd::Verbose(None),
        SlashCmd::Mcp(vec![]),
        SlashCmd::Skill(vec![]),
        SlashCmd::Remember(vec![]),
        SlashCmd::Instruct(vec![]),
        SlashCmd::InstructEdit(vec![]),
        SlashCmd::Pin(None),
        SlashCmd::Unpin(None),
        SlashCmd::Memories,
        SlashCmd::Forget(None),
        SlashCmd::Skin(None),
        SlashCmd::Panel(vec![]),
        SlashCmd::Browser(vec![]),
        SlashCmd::Open,
        SlashCmd::DeepResearch(vec![]),
        SlashCmd::Cancel(vec![]),
        SlashCmd::Search(vec![]),
        SlashCmd::Monitor(vec![]),
        SlashCmd::Model {
            pick: None,
            save: false,
            clear: false,
        },
        SlashCmd::Effort {
            level: None,
            save: false,
            clear: false,
        },
        SlashCmd::Login(None),
        SlashCmd::Secret {
            key: None,
            delete: false,
        },
        SlashCmd::Review(String::new()),
        SlashCmd::Ssh(vec![]),
        SlashCmd::Jobs(None),
        SlashCmd::Fg(None),
        SlashCmd::Bg,
        SlashCmd::Approve {
            id: None,
            allow: true,
        },
        SlashCmd::Approve {
            id: None,
            allow: false,
        },
        SlashCmd::Kill(None),
        SlashCmd::JobsMoved {
            verb: "kill".into(),
            id: None,
        },
        SlashCmd::Quit,
        SlashCmd::Unknown("x".into()),
    ]
}

/// Three lists describe the same set of commands — `parse_slash`, `HELP`,
/// and the completion table — and nothing but this test ties them
/// together. `/effort` shipped in the parser while missing from both of
/// the others; that is the drift this exists to catch.
/// The composer hint and `/help` describe the same keys; the skin list in
/// `/help` is the one `/skin` accepts. Both drifted by hand once.
#[test]
fn help_matches_the_composer_hint_and_the_skin_list() {
    let help = help_text();
    for key in ["Enter", "Shift+Enter", "Ctrl+V", "Ctrl+O", "Ctrl+D"] {
        assert!(
            super::super::app::enter_hint_for(true, true).contains(key) && help.contains(key),
            "{key} must appear in both the composer hint and /help"
        );
    }
    // Without the kitty protocol the hint teaches the Alt/Option chord, so
    // `/help` has to name it too — `Option/Alt+Enter` covers both platforms.
    #[cfg(target_os = "macos")]
    let fallback = "Option+Enter";
    #[cfg(not(target_os = "macos"))]
    let fallback = "Alt+Enter";
    assert!(
        super::super::app::enter_hint_for(false, true).contains(fallback),
        "unsupported-terminal hint must name {fallback}"
    );
    assert!(
        help.contains("Alt+Enter"),
        "/help must name the fallback chord"
    );
    for skin in super::super::theme::SKIN_NAMES.split(", ") {
        assert!(help.contains(skin), "/help does not list skin {skin}");
    }
    assert!(
        !help.contains("dark|"),
        "`dark` is an alias, not a listed skin"
    );
    // One group per row, indented under its heading — the wall of text
    // this replaced had every command on one line.
    assert!(help.contains("commands\n  chat      /clear"), "{help}");
    assert!(help.contains("\n  settings  /model"), "{help}");
    assert!(help.contains("\nkeys        Enter send"), "{help}");
}

#[test]
fn every_command_is_parsed_documented_and_offered() {
    for cmd in one_of_each() {
        let Some(name) = help_name(&cmd) else {
            continue;
        };
        let parsed = parse_slash(&format!("/{name}"));
        assert!(
            !matches!(parsed, Some(SlashCmd::Unknown(_)) | None),
            "/{name} is in the documented list but the parser rejects it: {parsed:?}"
        );
        assert!(
            help_text().contains(&format!("/{name}")),
            "/{name} works but /help never mentions it"
        );
        // A subcommand (`jobs fg`) is offered through its command's menu.
        let head = name.split(' ').next().unwrap_or(name);
        assert!(
            super::super::complete::offers(head),
            "/{name} works but the completion menu never offers it"
        );
    }
}

/// `/help`'s `/browser` row lists the modes, and it drifted: `live` shipped
/// as a route while the row still read `[--add|auth|testing|automation]`.
/// `every_command_is_parsed_documented_and_offered` cannot catch this — it
/// only asks whether `/browser` appears at all.
#[test]
fn help_lists_every_browser_mode() {
    let help = help_text();
    // The whole help text contains `auth` elsewhere (`mur auth login`), so
    // scope the check to the row that documents `/browser`.
    let row = help
        .lines()
        .find(|l| l.contains("/browser"))
        .expect("/help has no /browser row");
    for mode in ["--add", "auth", "testing", "automation", "live"] {
        assert!(
            row.contains(mode),
            "/help's /browser row never mentions {mode}: {row}"
        );
    }
}
