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
// page. Anything else, such as a lost connection, proves nothing.

/// The tool looked for its target first and did not find it, or could not read
/// the selector.
const NO_TARGET: [&str; 3] = [
    "does not match any elements.",
    "not found in the current page snapshot.",
    " while parsing ",
];
const TARGET_ARGS: [&str; 3] = ["target", "startTarget", "endTarget"];
/// The target cannot hold text.
const NOT_A_FIELD: [&str; 3] = [
    "Error: Element is not an <input>",
    "Error: Input of type ",
    "Error: Cannot type text into ",
];
const NOT_A_LIST: &str = "Error: Element is not a <select> element";
/// A step acts once, so a target that is not unique stopped it before that.
/// Typing with `submit` looks the field up again after the text is in.
const NOT_UNIQUE: &str = "strict mode violation";
/// The address was refused, or nothing was there to get the request. Only the
/// start of the reply counts, because the rest quotes the address.
const NOT_OPENED: [&str; 7] = [
    "### Error\nError: Access to \"",
    "### Error\nError: browserBackend.callTool: Protocol error (Page.navigate): Cannot navigate to invalid URL",
    "### Error\nError: browserBackend.callTool: net::ERR_ADDRESS_UNREACHABLE",
    "### Error\nError: browserBackend.callTool: net::ERR_CONNECTION_REFUSED",
    "### Error\nError: browserBackend.callTool: net::ERR_INTERNET_DISCONNECTED",
    "### Error\nError: browserBackend.callTool: net::ERR_NAME_NOT_RESOLVED",
    "### Error\nError: browserBackend.callTool: net::ERR_UNSAFE_PORT",
];
const UNKNOWN_KEY: &str = "### Error\nError: browserBackend.callTool: Unknown key: ";
/// Joins the keys of a combination. The first ones are already down when a
/// later one turns out to be unknown.
const KEY_JOINER: char = '+';

/// What follows can quote the typed text or the page.
const CALL_LOG: &str = "Call log:";
/// Starts each entry of the call log, and no other line of the reply.
const LOG_ENTRY: &str = "\u{1b}[2m";
/// Logged right before the mouse moves or clicks.
const POINTER_ACTS: [&str; 2] = ["performing click action", "performing hover action"];
/// As the last entry: the page was asked to check the element and, if it is
/// ready, to change it in the same go. No answer came back, or it had changed.
const PAGE_ACTS: [&str; 2] = ["waiting for element to be ", "selected specified option"];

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

/// Whether the server answered for the tool: bad arguments, no such tool, a
/// dialog in the way, or none to answer. A script can throw something close to
/// it, so the whole sentence has to match.
fn never_ran(req: &Request, error: &str) -> bool {
    let tool = req.tool_name().unwrap_or_default();
    [
        format!("Invalid arguments for tool \"{tool}\":"),
        format!("Tool \"{tool}\" not found"),
        format!("Error: Tool \"{tool}\" does not handle the modal state."),
        format!(
            "Error: The tool \"{tool}\" can only be used when there is related modal state present."
        ),
    ]
    .iter()
    .any(|answer| {
        error
            .strip_prefix("### Error\n")
            .is_some_and(|e| e.starts_with(answer))
    })
}

/// Whether `error` proves that `req` left the page alone. A script can fail
/// with any of these texts after it clicked something, so what is said about a
/// target counts only for a tool that takes one.
fn did_nothing(req: &Request, error: &str) -> bool {
    let arg = |name: &str| req.tool_args().and_then(|a| a.get(name));
    let (message, log) = error.split_once(CALL_LOG).unwrap_or((error, ""));
    let says = |known: &[&str]| known.iter().any(|k| message.contains(k));
    let starts = |known: &[&str]| known.iter().any(|k| error.starts_with(k));
    let mut entries = log.lines().filter(|line| line.starts_with(LOG_ENTRY));
    let has = |entry: &str, known: &[&str]| known.iter().any(|k| entry.contains(k));

    let action = RecordHook::action_for(req);
    let has_target = TARGET_ARGS.iter().any(|name| arg(name).is_some());
    if (action == Some(Action::Fill) || has_target) && says(&NO_TARGET) {
        return true;
    }
    match action {
        Some(Action::Click | Action::Hover) => {
            // Without a log there is no telling how far it got.
            let mut entries = entries.peekable();
            entries.peek().is_some() && !entries.any(|e| has(e, &POINTER_ACTS))
        }
        Some(Action::Fill) if says(&NOT_A_FIELD) => true,
        // The log is only that of the last part, and the text went in before.
        Some(Action::Fill) if is_true(req, SUBMIT_ARG) || is_true(req, SLOWLY_ARG) => false,
        Some(Action::Select) if says(&[NOT_A_LIST]) => true,
        Some(Action::Fill | Action::Select) => {
            says(&[NOT_UNIQUE]) || entries.next_back().is_some_and(|e| !has(e, &PAGE_ACTS))
        }
        Some(Action::Goto) => starts(&NOT_OPENED),
        Some(Action::Press) => {
            let key = arg("key").and_then(Value::as_str);
            starts(&[UNKNOWN_KEY]) && key.is_some_and(|k| !k.contains(KEY_JOINER))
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
