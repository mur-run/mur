//! Tools and arguments a [`super::Step`] cannot hold.
//!
//! Leaving one out silently makes replay act on a page in the wrong state, so
//! everything that is not known to be harmless marks the run as incomplete.
//! That includes tools a later `@playwright/mcp` adds.

use super::{Action, Reject};
use crate::proxy::Request;
use serde_json::Value;

/// Prefix of the tools that reach the browser. Others are MUR's own.
const BROWSER_TOOL_PREFIX: &str = "browser_";
const FILL_FORM: &str = "browser_fill_form";
const TABS: &str = "browser_tabs";
const TABS_LIST: &str = "list";
const LEFT_BUTTON: &str = "left";

/// Tools that leave the page as it was, or that replay does not need:
/// `browser_wait_for` because replay waits itself, `browser_close` because the
/// next `goto` opens a page again.
const HARMLESS: [&str; 31] = [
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
    "browser_wait_for",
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
        // Mostly used to read the page, but it can also change it.
        "browser_evaluate" => Coverage::Note(Reject::Script),
        "browser_resize" | "browser_emulate_media" => Coverage::Note(Reject::Display),
        "browser_verify_list_visible" => Coverage::Note(Reject::UnsupportedTool),
        _ => Coverage::Gap(Reject::UnsupportedTool),
    }
}

/// Whether `req` asks for something its recorded step would lose: replay
/// would click once with the left button, or select a single option.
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
        _ => false,
    }
}

/// Whether typing ends with Enter (`browser_type` with `submit`).
pub(super) fn submits(action: Action, req: &Request) -> bool {
    let submit = req.tool_args().and_then(|a| a.get("submit"));
    action == Action::Fill && submit.and_then(Value::as_bool) == Some(true)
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
