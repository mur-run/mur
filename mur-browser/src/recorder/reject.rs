//! Why a step was not recorded, and how the agent is told.

use serde_json::Value;

/// Why a step was not recorded. The action itself already worked, so the agent
/// sees this as a note on the result, never as an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    NoLocator,
    /// `assert_visible` without a `role:` locator. @playwright/mcp 0.0.82's
    /// `browser_verify_element_visible` takes `{ role, accessibleName }`, so
    /// replay cannot verify a step that only has testid/label/text locators.
    NoRoleLocator,
    IntentTooShort,
    RawSecret,
    /// A character typed into a password field with `browser_press_key`.
    PasswordKey,
    /// A tool no [`Action`] stands for.
    UnsupportedTool,
    /// A double, right or modified click, or not exactly one selected option.
    UnsupportedArgs,
    /// `browser_evaluate`: MUR cannot tell whether the script changed the page.
    Script,
    /// Window size or media settings.
    Display,
    /// `actions.yaml` could not be written; the I/O error is in the log.
    NotSaved,
}

impl std::fmt::Display for Reject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Reject::NoLocator => "no locator names this element alone",
            Reject::NotSaved => "actions.yaml could not be written (details in the MUR log)",
            Reject::NoRoleLocator => {
                "assert_visible needs the element's role and accessibleName from browser_snapshot"
            }
            Reject::UnsupportedTool => "a recording has no step for this tool",
            Reject::UnsupportedArgs => {
                "a step holds only a plain left click, or one selected option"
            }
            Reject::Script => {
                "replay does not run scripts; if this one changed the page, the replay will differ"
            }
            Reject::Display => "replay uses the default window size and media settings",
            Reject::IntentTooShort => "intent too short (need ≥ 4 chars)",
            Reject::PasswordKey => {
                "a password is not recorded key by key; type the whole password with browser_type"
            }
            Reject::RawSecret => {
                "value looks like a raw secret in a password field; use mur_secret to get a {{secret:…}} placeholder"
            }
        };
        f.write_str(s)
    }
}
impl std::error::Error for Reject {}

/// Tell the agent the step is missing from the recording. The action worked,
/// so this must not be an error: the agent would do it again, and a second
/// click can place a second order.
pub(super) fn add_note(resp: &mut Value, why: &Reject, gap: bool) {
    let effect = if gap {
        ". This recording is now incomplete and cannot be replayed"
    } else {
        ""
    };
    if let Some(content) = resp
        .get_mut("result")
        .and_then(|result| result.get_mut("content"))
        .and_then(Value::as_array_mut)
    {
        content.push(serde_json::json!({
            "type": "text",
            "text": format!("Note: the action worked; do not repeat it. MUR did not record it as a step: {why}{effect}")
        }));
    }
}
