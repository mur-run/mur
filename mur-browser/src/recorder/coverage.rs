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
// page. A timeout is not here, even one during the fill: the text may be in.

/// How the reply starts when the tool never ran: bad arguments, no such tool,
/// a dialog in the way, or none to answer.
const NEVER_RAN: [&str; 4] = [
    "### Error\nInvalid arguments for tool \"",
    "### Error\nTool \"",
    "### Error\nError: Tool \"",
    "### Error\nError: The tool \"",
];
/// The tool looked for its target first and did not find it.
const NO_TARGET: [&str; 2] = [
    "does not match any elements.",
    "not found in the current page snapshot.",
];
const TARGET_ARGS: [&str; 3] = ["target", "startTarget", "endTarget"];
/// The target cannot hold text.
const NOT_A_FIELD: &str = "Error: Element is not an <input>";
/// What follows can quote the typed text or the page.
const CALL_LOG: &str = "Call log:";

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

/// Whether `req`, which failed with `error`, may have changed the page first:
/// typing that goes on after the text is in, or a tool that would have left a
/// gap had it worked.
pub(super) fn may_be_half_done(req: &Request, error: &str) -> bool {
    let has_parts = match RecordHook::action_for(req) {
        Some(Action::Fill) => is_true(req, SUBMIT_ARG) || is_true(req, SLOWLY_ARG),
        Some(_) => false,
        None => matches!(of_unrecorded(req), Coverage::Gap(_)),
    };
    has_parts && !did_nothing(req, error)
}

/// Whether `error` proves that `req` left the page alone. A script can fail
/// with any of these texts after it clicked something, so what is said about a
/// target counts only for a tool that takes one.
fn did_nothing(req: &Request, error: &str) -> bool {
    let is_fill = RecordHook::action_for(req) == Some(Action::Fill);
    let has_target = req
        .tool_args()
        .is_some_and(|args| TARGET_ARGS.iter().any(|name| args.get(name).is_some()));
    let message = error.split(CALL_LOG).next().unwrap_or(error);
    NEVER_RAN.iter().any(|start| error.starts_with(start))
        || (is_fill || has_target) && NO_TARGET.iter().any(|known| message.contains(known))
        || is_fill && message.contains(NOT_A_FIELD)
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
