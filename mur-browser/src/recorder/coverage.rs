//! Tools and arguments a [`super::Step`] cannot hold.
//!
//! Leaving one out silently makes replay act on a page in the wrong state, so
//! everything that is not known to be harmless marks the run as incomplete.
//! That includes tools a later `@playwright/mcp` adds.

use super::{Action, RecordHook, Reject, SUBMIT_ARG};
use crate::proxy::Request;
use serde_json::Value;

/// Prefix of the tools that reach the browser. Others are MUR's own.
const BROWSER_TOOL_PREFIX: &str = "browser_";
const FILL_FORM: &str = "browser_fill_form";
const TABS: &str = "browser_tabs";
const TABS_LIST: &str = "list";
const LEFT_BUTTON: &str = "left";
const WAIT_FOR: &str = "browser_wait_for";
/// Types key by key, after what the field already holds. Replay fills the
/// field, which replaces it.
const SLOWLY_ARG: &str = "slowly";

// What @playwright/mcp 0.0.82 answers when a tool stopped before it touched the
// page. Everything else marks the run, so a text that a later version changes
// costs a recording instead of hiding a gap. Replies also quote the page and
// the typed text, so nothing is searched for in the middle of one.

const ERROR_HEAD: &str = "### Error\n";
/// The parts of a reply that can follow the error. A script can throw a text
/// with a heading of its own.
const NEXT_PARTS: [&str; 5] = [
    "\n### Page\n",
    "\n### Open tabs\n",
    "\n### Modal state\n",
    "\n### Snapshot\n",
    "\n### Events\n",
];
const TARGET_ARGS: [&str; 3] = ["target", "startTarget", "endTarget"];
const BAD_SELECTOR: &str = "Error: browserBackend.callTool: Unexpected token ";
/// The target cannot hold text, or is not a list.
const WRONG_ELEMENT: [&str; 4] = [
    "Error: browserBackend.callTool: Error: Element is not an <input>",
    "Error: browserBackend.callTool: Error: Element is not a <select> element",
    "Error: browserBackend.callTool: Error: Input of type ",
    "Error: browserBackend.callTool: Error: Cannot type text into ",
];
/// The server refused the address. A network error is not here: the
/// server may have got the request and sent the browser on to a dead address,
/// and the reply is the same.
const REFUSED_ADDRESS: &str = "Error: Access to \"";
const UNKNOWN_KEY: &str = "Error: browserBackend.callTool: Unknown key: ";
/// Joins the keys of a combination. The first ones are already down when a
/// later one turns out to be unknown.
const KEY_JOINER: char = '+';

const CALL_LOG: &str = "\nCall log:\n";
/// Around each entry of the call log. A second line of quoted text has none.
const DIM: &str = "\u{1b}[2m";
const DIM_END: &str = "\u{1b}[22m";
const LOG_BULLET: &str = "- ";
/// Follows the count of an entry that was logged several times in a row.
const LOG_TIMES: &str = " × ";
/// Logged right before the mouse moves or clicks. Playwright may try again
/// afterwards, so this counts wherever it is in the log.
const POINTER_ACTS: [&str; 3] = [
    "performing click action",
    "performing dblclick action",
    "performing hover action",
];
/// Only the first part of typing logs this; Enter and `slowly` do not.
const FILL_BEGAN: &str = "attempting fill action";
/// How an entry starts that is logged while Playwright looks for the element
/// or waits to try again.
const IDLE: [&str; 6] = [
    "waiting for locator(",
    "locator resolved to ",
    "retrying ",
    "element is not ",
    "did not find some options",
    "option being selected is not enabled",
];
/// For a click this is only a check. Filling and selecting change the element
/// in the same go, so there it proves nothing.
const CHECKS_ELEMENT: &str = "waiting for element to be ";

/// Tools that leave the page as it was, or that replay does not need:
/// `browser_close`, because the next `goto` opens a page again.
const HARMLESS: [&str; 30] = [
    "browser_annotate",
    "browser_close",
    "browser_console_messages",
    "browser_cookie_get",
    "browser_cookie_list",
    "browser_find",
    "browser_generate_locator",
    "browser_get_config",
    "browser_hide_highlight",
    "browser_highlight",
    "browser_localstorage_get",
    "browser_localstorage_list",
    "browser_network_request",
    "browser_network_requests",
    "browser_pdf_save",
    "browser_route_list",
    "browser_sessionstorage_get",
    "browser_sessionstorage_list",
    "browser_snapshot",
    "browser_start_recording",
    "browser_start_tracing",
    "browser_start_video",
    "browser_stop_recording",
    "browser_stop_tracing",
    "browser_stop_video",
    "browser_storage_state",
    "browser_take_screenshot",
    "browser_video_chapter",
    "browser_video_hide_actions",
    "browser_video_show_actions",
];

/// What a call that has no [`Action`] means for the recording.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Coverage {
    /// Nothing is lost.
    Whole,
    /// Something may be lost; the agent is told and the run is kept.
    Note(Reject),
    /// Replay would act on a page in the wrong state.
    Gap(Reject),
}

pub(super) fn of_unrecorded(req: &Request) -> Coverage {
    let Some(tool) = req.tool_name() else {
        return Coverage::Whole;
    };
    let only_lists_tabs = || {
        let action = req.tool_args().and_then(|a| a.get("action"));
        action.and_then(Value::as_str) == Some(TABS_LIST)
    };
    match tool {
        _ if !tool.starts_with(BROWSER_TOOL_PREFIX) || HARMLESS.contains(&tool) => Coverage::Whole,
        TABS if only_lists_tabs() => Coverage::Whole,
        // Replay waits for the next step's element, which may have been there
        // all along, before what the agent waited for.
        WAIT_FOR => Coverage::Note(Reject::Wait),
        // Mostly used to read the page, but it can also change it.
        "browser_evaluate" => Coverage::Note(Reject::Script),
        "browser_resize" | "browser_emulate_media" => Coverage::Note(Reject::Display),
        "browser_verify_list_visible" => Coverage::Note(Reject::UnsupportedTool),
        _ => Coverage::Gap(Reject::UnsupportedTool),
    }
}

/// Whether `req` asks for something its recorded step would lose: replay
/// would click once with the left button, select a single option, or replace
/// the text of a field.
pub(super) fn loses_arguments(action: Action, req: &Request) -> bool {
    let arg = |name: &str| req.tool_args().and_then(|a| a.get(name));
    match action {
        Action::Click => {
            arg("doubleClick").and_then(Value::as_bool) == Some(true)
                || arg("button")
                    .and_then(Value::as_str)
                    .is_some_and(|b| b != LEFT_BUTTON)
                || arg("modifiers")
                    .and_then(Value::as_array)
                    .is_some_and(|m| !m.is_empty())
        }
        Action::Select => arg("values")
            .and_then(Value::as_array)
            .is_some_and(|v| v.len() != 1),
        Action::Fill => is_true(req, SLOWLY_ARG),
        _ => false,
    }
}

fn is_true(req: &Request, name: &str) -> bool {
    let arg = req.tool_args().and_then(|a| a.get(name));
    arg.and_then(Value::as_bool) == Some(true)
}

/// Whether `req`, which failed with `error`, may have changed the page first.
/// A page can get a click and then hang until Playwright gives up on it.
pub(super) fn may_be_half_done(req: &Request, error: &str) -> bool {
    let changes_page = match RecordHook::action_for(req) {
        Some(action) => !action.is_assert(),
        None => matches!(of_unrecorded(req), Coverage::Gap(_)),
    };
    changes_page && !never_ran(req, error) && !did_nothing(req, error)
}

/// Whether `body` is `answer` and nothing more.
fn is_just(body: &str, answer: &str) -> bool {
    let rest = body.strip_prefix(answer);
    rest.is_some_and(|r| {
        r.trim_end().is_empty() || NEXT_PARTS.iter().any(|part| r.starts_with(part))
    })
}

/// Whether the server answered for the tool: bad arguments, no such tool, a
/// dialog in the way, or none to answer.
fn never_ran(req: &Request, error: &str) -> bool {
    let tool = req.tool_name().unwrap_or_default();
    let Some(body) = error.strip_prefix(ERROR_HEAD) else {
        return false;
    };
    body.starts_with(&format!("Invalid arguments for tool \"{tool}\":"))
        || [
            format!("Tool \"{tool}\" not found"),
            format!("Error: Tool \"{tool}\" does not handle the modal state."),
            format!(
                "Error: The tool \"{tool}\" can only be used when there is related modal state present."
            ),
        ]
        .iter()
        .any(|answer| is_just(body, answer))
}

/// Whether the target was not on the page. Every tool looks before it acts.
fn has_no_target(req: &Request, body: &str) -> bool {
    let arg = |name: &&str| req.tool_args()?.get(*name)?.as_str();
    TARGET_ARGS.iter().filter_map(arg).any(|target| {
        is_just(
            body,
            &format!("Error: \"{target}\" does not match any elements."),
        ) || body.starts_with(&format!(
            "Error: Ref {target} not found in the current page snapshot."
        )) || body.starts_with(BAD_SELECTOR)
    })
}

/// The entries of the call log, without colour, bullet and count. One that is
/// laid out differently is kept as it is, so that it matches nothing known.
fn log_entries(body: &str) -> Vec<&str> {
    fn entry(line: &str) -> Option<&str> {
        let text = line.strip_prefix(DIM)?.trim_start();
        let text = text.strip_suffix(DIM_END).unwrap_or(text);
        match text.split_once(LOG_TIMES) {
            Some((count, rest)) if count.parse::<u32>().is_ok() => Some(rest),
            _ => text.strip_prefix(LOG_BULLET),
        }
    }
    let log = body.split_once(CALL_LOG).map_or("", |(_, log)| log);
    log.lines()
        .filter(|line| line.starts_with(DIM))
        .map(|line| entry(line).unwrap_or(line))
        .collect()
}

/// Whether `entry` says how long Playwright pauses before it tries again.
fn is_pause(entry: &str) -> bool {
    let time = entry
        .strip_prefix("waiting ")
        .and_then(|e| e.strip_suffix("ms"));
    time.is_some_and(|t| t.parse::<u32>().is_ok())
}

/// Whether `error` proves that `req` left the page alone.
fn did_nothing(req: &Request, error: &str) -> bool {
    let Some(body) = error.strip_prefix(ERROR_HEAD) else {
        return false;
    };
    if has_no_target(req, body) {
        return true;
    }
    let entries = log_entries(body);
    let ends_idle = |also: &[&str]| {
        entries.last().is_some_and(|last| {
            is_pause(last) || IDLE.iter().chain(also).any(|known| last.starts_with(known))
        })
    };
    let wrong_element = || WRONG_ELEMENT.iter().any(|known| body.starts_with(known));
    match RecordHook::action_for(req) {
        Some(Action::Click | Action::Hover) => {
            ends_idle(&[CHECKS_ELEMENT]) && !entries.iter().any(|e| POINTER_ACTS.contains(e))
        }
        Some(Action::Fill) => {
            // What comes after the text looks the field up again.
            let one_part = !is_true(req, SUBMIT_ARG) && !is_true(req, SLOWLY_ARG);
            wrong_element() || ends_idle(&[]) && (one_part || entries.contains(&FILL_BEGAN))
        }
        Some(Action::Select) => wrong_element() || ends_idle(&[]),
        Some(Action::Goto) => body.starts_with(REFUSED_ADDRESS),
        Some(Action::Press) => {
            let key = req.tool_args().and_then(|a| a.get("key")?.as_str());
            body.starts_with(UNKNOWN_KEY) && key.is_some_and(|k| !k.contains(KEY_JOINER))
        }
        _ => false,
    }
}

/// Whether typing ends with Enter (`browser_type` with `submit`).
pub(super) fn submits(action: Action, req: &Request) -> bool {
    action == Action::Fill && is_true(req, SUBMIT_ARG)
}

/// Why `req` must not run while recording, when the same thing can be done in
/// a way that is recorded.
pub(super) fn refusal(req: &Request) -> Option<String> {
    (req.tool_name()? == FILL_FORM).then(|| {
        "Nothing was filled in: MUR cannot record browser_fill_form as steps. \
         Fill the fields one at a time: browser_type for text, browser_click \
         for a checkbox or radio, browser_select_option for a list"
            .to_owned()
    })
}
