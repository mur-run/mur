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
        ("browser_wait_for", serde_json::json!({"text": "x"})),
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

#[test]
fn typing_with_submit_records_the_enter_key() {
    let mut hook = recording(Mode::Test);
    let typed = serde_json::json!({"element": "Search", "text": "pears", "submit": true});
    worked(&mut hook, "browser_type", typed, false);
    let steps: Vec<_> = hook
        .run()
        .steps
        .iter()
        .map(|s| (s.step, s.action, s.value.as_deref().unwrap()))
        .collect();
    assert_eq!(
        steps,
        [(1, Action::Fill, "pears"), (2, Action::Press, "Enter")]
    );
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
