//! Actions that worked but are not in the steps.

use super::*;

/// Feed one tool call that worked through the hook's response path.
fn worked(hook: &mut RecordHook, name: &str, args: Value, sensitive: bool) -> String {
    let req = tools_call(name, args);
    if sensitive {
        hook.sensitive.insert(req.id.as_ref().unwrap().to_string());
    }
    let resp =
        serde_json::json!({"id": 1, "result": {"content": [{"type": "text", "text": "ok"}]}});
    reply_text(&hook.note_result(&req, resp))
}

/// A password typed key by key leaves no placeholder behind, so the gap itself
/// has to be in the file: only the recording agent ever sees the note.
#[test]
fn an_action_that_was_not_recorded_is_marked_in_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("actions.yaml");
    let mut hook = hook_with_snapshot(TWO_SAVE_BUTTONS);
    hook.actions_path = Some(path.clone());
    let url = serde_json::json!({"url": "https://a.test/"});
    worked(&mut hook, "browser_navigate", url, false);
    let key = serde_json::json!({"key": "Q"});
    let note = worked(&mut hook, "browser_press_key", key, true);
    assert!(note.contains("cannot be replayed"), "{note}");
    let save = serde_json::json!({"ref": "e2", "element": "Save"});
    worked(&mut hook, "browser_click", save, false);

    let yaml = std::fs::read_to_string(&path).unwrap();
    let run = from_yaml(&yaml).unwrap();
    let gaps: Vec<_> = run
        .missing
        .iter()
        .map(|m| (m.after_step, m.action.as_str()))
        .collect();
    assert_eq!(
        gaps,
        [(1, "browser_press_key"), (1, "browser_click")],
        "{yaml}"
    );
    assert!(!yaml.contains('Q'), "the key is not written down: {yaml}");
}

/// A check does not change the page. Marking it would also make a run useless
/// after the agent repeats the check the right way.
#[test]
fn an_unrecorded_check_does_not_mark_the_run() {
    let mut hook = hook_with_snapshot(TWO_SAVE_BUTTONS);
    let args = serde_json::json!({"role": "button", "accessibleName": "Save"});
    let note = worked(&mut hook, "browser_verify_element_visible", args, false);
    assert!(note.contains("did not record"), "{note}");
    assert!(hook.run().missing.is_empty());
}

/// The step is still in memory and the next save writes it.
#[test]
fn a_failed_save_is_not_a_missing_step() {
    let dir = tempfile::tempdir().unwrap();
    let mut hook = hook_with_snapshot("");
    // A directory where the file should be makes every write fail.
    hook.actions_path = Some(dir.path().to_path_buf());
    let url = serde_json::json!({"url": "https://a.test/"});
    worked(&mut hook, "browser_navigate", url, false);
    assert_eq!(hook.run().steps.len(), 1);
    assert!(hook.run().missing.is_empty());
}

#[test]
fn an_unrecorded_action_keeps_its_successful_reply() {
    let mut resp =
        serde_json::json!({"id": 1, "result": {"content": [{"type": "text", "text": "ok"}]}});
    add_note(&mut resp, &Reject::NoLocator, true);
    assert!(resp.get("error").is_none());
    assert!(reply_text(&resp).starts_with("ok\nNote: the action worked; do not repeat it."));
}

fn recording(mode: Mode) -> RecordHook {
    let mut hook = hook_with_snapshot(TWO_SAVE_BUTTONS);
    hook.run.mode = mode;
    hook
}

/// Replay cannot do these, so leaving them out silently would make it act on a
/// page in the wrong state. A tool nobody has classified counts as one.
#[test]
fn a_tool_that_cannot_be_recorded_marks_the_run() {
    for (tool, args) in [
        ("browser_drag", serde_json::json!({})),
        ("browser_file_upload", serde_json::json!({"paths": ["/a"]})),
        ("browser_navigate_back", serde_json::json!({})),
        ("browser_tabs", serde_json::json!({"action": "select"})),
        ("browser_some_future_tool", serde_json::json!({})),
    ] {
        let mut hook = recording(Mode::Automation);
        let note = worked(&mut hook, tool, args, false);
        assert!(note.contains("cannot be replayed"), "{tool}: {note}");
        assert_eq!(hook.run().missing[0].action, tool);
        assert!(hook.run().ensure_complete().is_err(), "{tool}");
    }
}

#[test]
fn a_tool_that_only_looks_leaves_the_run_whole() {
    for (tool, args) in [
        ("browser_snapshot", serde_json::json!({})),
        ("browser_tabs", serde_json::json!({"action": "list"})),
        ("browser_close", serde_json::json!({})),
        ("mur_other", serde_json::json!({})),
    ] {
        let mut hook = recording(Mode::Test);
        assert_eq!(worked(&mut hook, tool, args, false), "ok", "{tool}");
        assert!(hook.run().missing.is_empty(), "{tool}");
    }
}

/// These may or may not matter to a replay; the agent is told, the run is kept.
#[test]
fn a_script_or_an_unsupported_check_is_noted_only() {
    for tool in ["browser_evaluate", "browser_verify_list_visible"] {
        let mut hook = recording(Mode::Test);
        let note = worked(&mut hook, tool, serde_json::json!({}), false);
        assert!(note.contains("did not record"), "{tool}: {note}");
        assert!(hook.run().missing.is_empty(), "{tool}");
    }
}

/// A step has no place for these arguments: replay would do a plain click, or
/// select one option.
#[test]
fn an_argument_a_step_cannot_hold_marks_the_run() {
    for (tool, extra) in [
        ("browser_click", serde_json::json!({"doubleClick": true})),
        ("browser_click", serde_json::json!({"button": "right"})),
        ("browser_click", serde_json::json!({"modifiers": ["Shift"]})),
        (
            "browser_select_option",
            serde_json::json!({"values": ["a", "b"]}),
        ),
        // Added to what the field holds; replay would replace it.
        (
            "browser_type",
            serde_json::json!({"text": "x", "slowly": true}),
        ),
    ] {
        let mut hook = recording(Mode::Test);
        let mut args = extra.clone();
        args["element"] = "Only one".into();
        worked(&mut hook, tool, args, false);
        assert!(hook.run().steps.is_empty(), "{extra}");
        assert_eq!(hook.run().missing.len(), 1, "{extra}");
    }
    let mut hook = recording(Mode::Test);
    let plain = serde_json::json!({"element": "Only one", "doubleClick": false,
        "button": "left", "modifiers": []});
    worked(&mut hook, "browser_click", plain, false);
    assert_eq!(hook.run().steps.len(), 1);
    assert!(hook.run().missing.is_empty());
}

/// Playwright presses Enter on the field itself, wherever the focus went, so
/// replay has to ask for the same thing instead of pressing a key.
#[test]
fn typing_with_submit_is_one_step_that_submits_again() {
    let mut hook = recording(Mode::Test);
    let typed = serde_json::json!({"element": "Search", "text": "pears", "submit": true});
    worked(&mut hook, "browser_type", typed, false);
    let plain = serde_json::json!({"element": "Search", "text": "pears"});
    worked(&mut hook, "browser_type", plain, false);
    let steps = from_yaml(&to_yaml(hook.run()).unwrap()).unwrap().steps;
    assert_eq!(steps.len(), 2, "{steps:?}");
    let (tool, args) = call_for(&steps[0]).unwrap();
    assert_eq!(
        (tool.as_str(), &args["submit"]),
        ("browser_type", &true.into())
    );
    let (_, args) = call_for(&steps[1]).unwrap();
    assert!(args.get("submit").is_none(), "{args}");
}

#[test]
fn a_password_typed_with_submit_is_still_masked() {
    let mut hook = recording(Mode::Test);
    let typed = serde_json::json!({"element": "Password", "text": "hunter2", "submit": true});
    worked(&mut hook, "browser_type", typed, true);
    let yaml = to_yaml(hook.run()).unwrap();
    assert!(!yaml.contains("hunter2"), "{yaml}");
    assert!(yaml.contains(SECRET_PLACEHOLDER_PREFIX), "{yaml}");
}

/// Answer one tool call with a Playwright error.
fn failed(hook: &mut RecordHook, name: &str, args: Value, error: &str) -> String {
    let content = serde_json::json!([{"type": "text", "text": error}]);
    let resp = serde_json::json!({"id": 1, "result": {"content": content, "isError": true}});
    let reply = hook.note_result(&tools_call(name, args), resp);
    assert_eq!(reply["result"]["isError"], true, "it stays a failure");
    reply_text(&reply)
}

// What @playwright/mcp 0.0.82 answers, colour codes included.
const ENTER_TIMED_OUT: &str = "### Error\nTimeoutError: browserBackend.callTool: Timeout 5000ms exceeded.\nCall log:\n\u{1b}[2m  - waiting for locator('#q')\u{1b}[22m\n";
const FILL_FAILED: &str = "### Error\nError: browserBackend.callTool: Error: Element is not an <input>\nCall log:\n\u{1b}[2m  - waiting for locator('#go')\u{1b}[22m\n\u{1b}[2m    - fill(\"x\")\u{1b}[22m\n\u{1b}[2m  - attempting fill action\u{1b}[22m\n";
const FILL_TIMED_OUT: &str = "### Error\nTimeoutError: browserBackend.callTool: Timeout 5000ms exceeded.\nCall log:\n\u{1b}[2m    - fill(\"x\")\u{1b}[22m\n\u{1b}[2m  - attempting fill action\u{1b}[22m\n";
const BAD_ARGS: &str = "### Error\nInvalid arguments for tool \"browser_drag\":\nx";
const NO_TOOL: &str = "### Error\nTool \"browser_drag\" not found";
const NO_MATCH: &str = "### Error\nError: \"#missing\" does not match any elements.";
const OLD_REF: &str = "### Error\nError: Ref e999 not found in the current page snapshot. Try capturing new snapshot.";

/// The text goes in first and Enter is pressed after it, so a failure can
/// leave the text behind.
#[test]
fn typing_that_failed_halfway_marks_the_run() {
    for extra in ["submit", "slowly"] {
        let mut args = serde_json::json!({"element": "Search", "text": "pears"});
        args[extra] = true.into();
        let mut hook = recording(Mode::Test);
        let note = failed(&mut hook, "browser_type", args.clone(), ENTER_TIMED_OUT);
        assert!(note.contains("cannot be replayed"), "{extra}: {note}");
        assert!(!note.contains("the action worked"), "{extra}: {note}");
        assert!(hook.run().ensure_complete().is_err(), "{extra}");
        assert!(hook.run().steps.is_empty(), "{extra}");

        let mut live = recording(Mode::Live);
        let reply = failed(&mut live, "browser_type", args, ENTER_TIMED_OUT);
        assert_eq!(reply, ENTER_TIMED_OUT);
    }
}

/// Playwright logs the attempt before it fills, so a timeout there does not
/// prove that the field is still empty.
#[test]
fn a_fill_that_timed_out_may_have_typed() {
    let mut hook = recording(Mode::Test);
    let args = serde_json::json!({"element": "x", "text": "x", "submit": true});
    failed(&mut hook, "browser_type", args, FILL_TIMED_OUT);
    assert_eq!(hook.run().missing.len(), 1);
}

/// A script can click one button and then throw on the next.
#[test]
fn a_tool_that_failed_halfway_marks_the_run() {
    for tool in ["browser_run_code_unsafe", "browser_drag"] {
        let mut hook = recording(Mode::Test);
        let note = failed(&mut hook, tool, serde_json::json!({}), ENTER_TIMED_OUT);
        assert!(note.contains("cannot be replayed"), "{tool}: {note}");
        assert_eq!(hook.run().missing[0].action, tool);
    }
    for error in [BAD_ARGS, NO_TOOL, NO_MATCH, OLD_REF] {
        let mut hook = recording(Mode::Test);
        let args = serde_json::json!({"startTarget": "#missing", "endTarget": "e999"});
        let reply = failed(&mut hook, "browser_drag", args, error);
        assert_eq!(reply, error);
        assert!(hook.run().missing.is_empty(), "{error}");
    }
    // Looking at the page changes nothing, however it fails.
    let mut hook = recording(Mode::Test);
    let args = serde_json::json!({"text": "x"});
    failed(&mut hook, "browser_wait_for", args, ENTER_TIMED_OUT);
    assert!(hook.run().missing.is_empty());
}

/// The script clicked, and then its own fill failed with an error that means
/// "nothing happened" when `browser_type` gives it.
#[test]
fn a_script_error_does_not_prove_that_nothing_happened() {
    for error in [FILL_FAILED, NO_MATCH, OLD_REF] {
        let mut hook = recording(Mode::Test);
        hook.pending_intent = Some("add to the cart".into());
        let args = serde_json::json!({"code": "async page => {}"});
        failed(&mut hook, "browser_run_code_unsafe", args, error);
        assert_eq!(hook.run().missing.len(), 1, "{error}");
        assert!(hook.pending_intent.is_none(), "it was for this action");
    }
}

/// The call log quotes what was typed.
#[test]
fn typed_text_in_the_call_log_proves_nothing() {
    let quoted = FILL_TIMED_OUT.replace("fill(\"x\")", "fill(\"it does not match any elements.\")");
    let mut hook = recording(Mode::Test);
    let args = serde_json::json!({"element": "x", "text": "x", "submit": true});
    failed(&mut hook, "browser_type", args, &quoted);
    assert_eq!(hook.run().missing.len(), 1);
}

/// A reply of @playwright/mcp 0.0.82 that ends in a call log.
fn with_log(message: &str, log: &[&str]) -> String {
    let dim = |line: &&str| format!("\u{1b}[2m  {line}\u{1b}[22m\n");
    let log: String = log.iter().map(dim).collect();
    format!("### Error\n{message}\nCall log:\n{log}")
}

const TIMED_OUT: &str = "TimeoutError: browserBackend.callTool: Timeout 5000ms exceeded.";
const FOUND: &str = "- waiting for locator('#x')";
const CHECKING: &str = "  - waiting for element to be visible and enabled";
const PAUSED: &str = "    - waiting 500ms";

/// The page got the action and then kept Playwright waiting. An agent goes on
/// from there, and replay would not.
#[test]
fn a_step_that_timed_out_after_it_acted_marks_the_run() {
    let click = with_log(TIMED_OUT, &[FOUND, "  - performing click action"]);
    let hover = with_log(TIMED_OUT, &[FOUND, "  - performing hover action"]);
    let in_page = with_log(TIMED_OUT, &[FOUND, CHECKING]);
    let goto = with_log(TIMED_OUT, &["- navigating to \"https://a.test/\""]);
    let double = with_log(TIMED_OUT, &[FOUND, "  - performing dblclick action"]);
    // Clicked, missed, and was about to try again.
    let again = with_log(TIMED_OUT, &["  - performing click action", PAUSED]);
    let new_layout = with_log(TIMED_OUT, &[FOUND, "  * clicked"]);
    let renamed = with_log(TIMED_OUT, &[FOUND, "  - doing the click"]);
    // The first address got the request and sent the browser on to this one.
    let moved = with_log(
        "Error: browserBackend.callTool: net::ERR_NAME_NOT_RESOLVED at https://a.test/",
        &["- navigating to \"https://a.test/\""],
    );
    let closed = "### Error\nError: browserBackend.callTool: Target page has been closed";
    for (tool, error) in [
        ("browser_click", click.as_str()),
        ("browser_click", &double),
        ("browser_click", &again),
        ("browser_click", &renamed),
        ("browser_click", &new_layout),
        ("browser_type", &renamed),
        ("browser_navigate", &moved),
        ("browser_hover", &hover),
        ("browser_type", &in_page),
        ("browser_select_option", &in_page),
        ("browser_navigate", &goto),
        ("browser_press_key", closed),
    ] {
        let mut hook = recording(Mode::Test);
        let note = failed(&mut hook, tool, serde_json::json!({"target": "#x"}), error);
        assert!(note.contains("cannot be replayed"), "{tool}: {note}");
        assert_eq!(hook.run().missing[0].action, tool);
        assert!(hook.run().steps.is_empty(), "{tool}");
    }
}

/// The page drew a second field when the text went in, and its placeholder
/// says what a missing target would.
#[test]
fn quoted_page_text_does_not_prove_that_nothing_was_typed() {
    let two = with_log(
        "Error: browserBackend.callTool: Error: strict mode violation: locator('#x') resolved to 2 elements:\n    2) <input placeholder=\"it does not match any elements. while parsing Error: Element is not an <input>\"/>\n",
        &[FOUND],
    );
    let mut hook = recording(Mode::Test);
    let args = serde_json::json!({"target": "#x", "text": "x", "submit": true});
    failed(&mut hook, "browser_type", args, &two);
    assert_eq!(hook.run().missing.len(), 1);
}

/// The log is that of the text, not of the Enter after it.
#[test]
fn submitting_to_a_disabled_field_leaves_the_run_whole() {
    let log = [FOUND, "- attempting fill action", CHECKING, PAUSED];
    let mut hook = recording(Mode::Test);
    let args = serde_json::json!({"target": "#x", "text": "x", "submit": true});
    failed(&mut hook, "browser_type", args, &with_log(TIMED_OUT, &log));
    assert!(hook.run().missing.is_empty());
}

/// Control is down by the time the second key turns out to be unknown.
#[test]
fn an_unknown_key_in_a_combination_marks_the_run() {
    let error = "### Error\nError: browserBackend.callTool: Unknown key: \"Nonsense\"";
    let mut hook = recording(Mode::Test);
    let args = serde_json::json!({"key": "Control+Nonsense"});
    failed(&mut hook, "browser_press_key", args, error);
    assert_eq!(hook.run().missing.len(), 1);
}

/// Agents get targets wrong all the time; that must not cost the recording.
#[test]
fn a_step_that_never_acted_leaves_the_run_whole() {
    let disabled = with_log(TIMED_OUT, &[FOUND, CHECKING, PAUSED]);
    let repeated = with_log(TIMED_OUT, &["    9 × waiting for element", PAUSED]);
    let page_text = with_log(
        TIMED_OUT,
        &[
            "  - locator resolved to <b>performing click action</b>",
            PAUSED,
        ],
    );
    let two = with_log(
        "Error: browserBackend.callTool: Error: strict mode violation: 2 elements",
        &[FOUND],
    );
    let selector = "### Error\nError: browserBackend.callTool: Unexpected token \"#\" while parsing css selector \"#[[\".";
    let no_select = with_log(
        "Error: browserBackend.callTool: Error: Element is not a <select> element",
        &[FOUND, CHECKING],
    );
    let checkbox = with_log(
        "Error: browserBackend.callTool: Error: Input of type \"checkbox\" cannot be filled",
        &[FOUND, CHECKING],
    );
    let key = "### Error\nError: browserBackend.callTool: Unknown key: \"Nonsense\"";
    let blocked = "### Error\nError: Access to \"file:\" protocol is blocked.";
    let no_match = NO_MATCH.replace("#missing", "#x");
    let old_ref = OLD_REF.replace("e999", "#x");
    let mut cases = vec![
        ("browser_select_option", no_select.as_str()),
        ("browser_type", &checkbox),
        ("browser_navigate", blocked),
        ("browser_press_key", key),
        // A check changes nothing, however it fails.
        ("browser_verify_text_visible", &disabled),
    ];
    for tool in ["browser_click", "browser_type", "browser_select_option"] {
        for error in [
            &disabled, &repeated, &page_text, &two, selector, &no_match, &old_ref,
        ] {
            cases.push((tool, error));
        }
    }
    for (tool, error) in cases {
        let mut hook = recording(Mode::Test);
        let args = serde_json::json!({"target": "#x", "key": "Nonsense"});
        assert_eq!(failed(&mut hook, tool, args, error), error, "{tool}");
        assert!(hook.run().missing.is_empty(), "{tool}: {error}");
    }
}

/// A dialog in the way stops every tool before it runs; a script can throw
/// something that only starts the same.
#[test]
fn only_the_servers_own_words_prove_that_a_tool_never_ran() {
    let tool = "browser_run_code_unsafe";
    for (error, marked) in [
        ("Error: Tool \"cart\" is broken", true),
        ("Error: Tool \"browser_run_code_unsafe\" is broken", true),
        ("Error: The tool \"cart\" is broken", true),
        (
            "Error: Tool \"browser_run_code_unsafe\" does not handle the modal state. Oops",
            true,
        ),
        (
            "Error: Tool \"browser_run_code_unsafe\" does not handle the modal state.\n### Cleanup failed\nx",
            true,
        ),
        (
            "Error: Tool \"browser_run_code_unsafe\" does not handle the modal state.",
            false,
        ),
        (
            "Error: Tool \"browser_run_code_unsafe\" does not handle the modal state.\n### Modal state\n- x",
            false,
        ),
    ] {
        let mut hook = recording(Mode::Test);
        let args = serde_json::json!({"code": "async page => {}"});
        failed(&mut hook, tool, args, &format!("### Error\n{error}"));
        assert_eq!(!hook.run().missing.is_empty(), marked, "{error}");
    }
}

/// Such a reply has no content to add the note to.
#[test]
fn a_protocol_error_carries_the_note_too() {
    let mut hook = recording(Mode::Test);
    let req = tools_call("browser_drag", serde_json::json!({}));
    let error = serde_json::json!({"code": -32603, "message": "connection lost"});
    let resp = hook.note_result(&req, serde_json::json!({"id": 1, "error": error}));
    let message = resp["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("connection lost\n"), "{message}");
    assert!(message.contains("cannot be replayed"), "{message}");
    assert_eq!(hook.run().missing.len(), 1);
}

#[test]
fn typing_that_never_started_leaves_the_run_whole() {
    let on = |target| serde_json::json!({"target": target, "text": "x", "submit": true});
    let (submit, old) = (on("#missing"), on("e999"));
    let plain = serde_json::json!({"target": "#q", "text": "x"});
    for (args, error) in [
        (&submit, FILL_FAILED),
        (&submit, NO_MATCH),
        (&old, OLD_REF),
        (&plain, ENTER_TIMED_OUT),
    ] {
        let mut hook = recording(Mode::Test);
        assert_eq!(
            failed(&mut hook, "browser_type", args.clone(), error),
            error
        );
        assert!(hook.run().missing.is_empty(), "{error}");
    }
}

/// A save that fails must not leave the older, complete-looking file to be
/// replayed without the action that was just done.
#[cfg(unix)]
#[test]
fn a_failed_save_leaves_nothing_to_replay_until_the_next_one_works() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("actions.yaml");
    let mut hook = recording(Mode::Test);
    hook.actions_path = Some(path.clone());
    let url = serde_json::json!({"url": "https://a.test/"});
    worked(&mut hook, "browser_navigate", url.clone(), false);
    assert!(path.exists());

    hook.fail_saves = true;
    let note = worked(&mut hook, "browser_drag", serde_json::json!({}), false);
    assert!(note.contains("could not be written"), "{note}");
    assert!(!path.exists(), "the stale file is out of the way");

    hook.fail_saves = false;
    worked(&mut hook, "browser_navigate", url, false);
    let run = from_yaml(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!((run.steps.len(), run.missing.len()), (2, 1));
    let left = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(left, 1, "the set-aside copy is cleaned up");
}

/// Nothing on disk can be changed, so the agent is the only one who can know.
#[cfg(unix)]
#[test]
fn a_stale_file_that_cannot_be_moved_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut hook = recording(Mode::Test);
    hook.actions_path = Some(dir.path().join("actions.yaml"));
    let url = serde_json::json!({"url": "https://a.test/"});
    worked(&mut hook, "browser_navigate", url.clone(), false);
    let mode = |m| std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(m)).unwrap();
    mode(0o500);
    if std::fs::write(dir.path().join("probe"), "").is_ok() {
        return; // root ignores the mode
    }
    let note = worked(&mut hook, "browser_navigate", url, false);
    mode(0o700);
    assert!(note.contains("do not replay"), "{note}");
}

/// Replay waits only for the next element. A button that was there all along
/// would be clicked before the text the agent waited for.
#[test]
fn a_wait_replay_does_not_do_is_noted() {
    for args in [
        serde_json::json!({"time": 3}),
        serde_json::json!({"text": "Discount applied"}),
        serde_json::json!({"textGone": "Loading"}),
    ] {
        let mut hook = recording(Mode::Test);
        let note = worked(&mut hook, "browser_wait_for", args, false);
        assert!(note.contains("did not record"), "{note}");
        assert!(hook.run().missing.is_empty());
    }
}

/// Each field can be recorded on its own, so the form is refused before
/// anything is filled in and the recording stays whole.
#[test]
fn a_whole_form_is_refused_up_front_only_when_it_would_be_replayed() {
    let req = tools_call("browser_fill_form", serde_json::json!({"fields": []}));
    for mode in [Mode::Test, Mode::Automation] {
        let why = recording(mode).refuse_up_front(&req).unwrap();
        assert!(why.contains("Nothing was filled in"), "{why}");
        assert!(why.contains("browser_type"), "{why}");
    }
    assert!(recording(Mode::Live).refuse_up_front(&req).is_none());
}

/// A live session is never replayed, so the agent is not bothered.
#[test]
fn a_live_session_works_as_before() {
    let mut hook = recording(Mode::Live);
    for tool in ["browser_drag", "browser_fill_form", "browser_evaluate"] {
        let reply = worked(&mut hook, tool, serde_json::json!({}), false);
        assert_eq!(reply, "ok", "{tool}");
    }
    let double = serde_json::json!({"element": "Only one", "doubleClick": true});
    worked(&mut hook, "browser_click", double, false);
    assert_eq!(hook.run().steps.len(), 1);
    assert!(hook.run().missing.is_empty());
}

/// An intent meant for a step that was left out must not label the next one.
#[test]
fn a_skipped_action_uses_up_its_intent() {
    let mut hook = recording(Mode::Test);
    hook.pending_intent = Some("drag the card".into());
    worked(&mut hook, "browser_drag", serde_json::json!({}), false);
    let url = serde_json::json!({"url": "https://a.test/"});
    worked(&mut hook, "browser_navigate", url, false);
    assert_ne!(hook.run().steps[0].intent, "drag the card");
}
