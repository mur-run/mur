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
        .map(|m| (m.after_step, m.action))
        .collect();
    assert_eq!(gaps, [(1, Action::Press), (1, Action::Click)], "{yaml}");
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
