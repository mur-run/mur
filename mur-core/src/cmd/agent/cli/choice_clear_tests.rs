use super::*;
use mur_common::llm::Effort;
use serde_json::json;

const NOW: &str = "7@t";

fn scoped() -> Value {
    json!({ SCOPE_KEY: SCOPE_SESSION })
}

/// A window that set both halves on the runtime running as [`NOW`], which
/// answered `/effort` with `scope: session`.
fn chosen() -> SessionChoice {
    let mut c = SessionChoice::default();
    c.model_ref = Some("fast".into());
    c.effort = Some(Effort::Low);
    c.effort_scoped_at = Some(NOW.into());
    c.mark_model_applied(Some(NOW.into()));
    c.mark_effort_applied(Some(NOW.into()));
    c
}

fn app_with(c: SessionChoice) -> App {
    let mut app = App::test_fixture();
    app.choice = c;
    app
}

fn last_line(app: &App) -> String {
    format!("{:?}", app.messages.last())
}

#[test]
fn only_a_session_scope_reply_counts_as_per_window() {
    assert!(is_session_scoped(&scoped()));
    assert!(!is_session_scoped(&json!({ SCOPE_KEY: "agent" })));
    assert!(!is_session_scoped(&json!({ "level": null })));
    assert!(!is_session_scoped(&Value::Null));
}

#[test]
fn clear_refuses_save_and_a_name() {
    assert!(bad_combo("model", None, false).is_none());
    let save = bad_combo("effort", None, true).unwrap();
    assert!(save.contains("mur agent effort <agent> --clear"), "{save}");
    assert!(
        bad_combo("model", Some("fast"), false)
            .unwrap()
            .contains("fast")
    );
}

#[test]
fn nothing_chosen_sends_nothing() {
    let c = SessionChoice::default();
    assert_eq!(plan(&c, Half::Model, Some(NOW)), Plan::AlreadyDefault);
    assert_eq!(plan(&c, Half::Effort, Some(NOW)), Plan::AlreadyDefault);
}

/// Review blocking #1: an effort set on an older runtime, then that runtime
/// stopped — the clear must reset locally, not be refused.
#[test]
fn runtime_stopped_resets_locally_even_when_never_scoped() {
    let mut c = chosen();
    c.effort_scoped_at = None;
    assert_eq!(plan(&c, Half::Effort, None), Plan::LocalOnly);
    assert_eq!(plan(&c, Half::Model, None), Plan::LocalOnly);
}

#[test]
fn same_scoped_runtime_dials() {
    let c = chosen();
    assert_eq!(plan(&c, Half::Effort, Some(NOW)), Plan::Dial);
    assert_eq!(plan(&c, Half::Model, Some(NOW)), Plan::Dial);
}

/// Review blocking #2: the runtime that answered `scope: session` was
/// replaced. If the new start was sent our effort (a resend) its scope is
/// unknown → refuse; if it never was, it holds nothing → local reset.
#[test]
fn a_replaced_runtime_is_not_trusted_on_the_old_scope() {
    let c = chosen();
    c.mark_effort_applied(Some("8@u".into())); // resent to the new start
    assert_eq!(plan(&c, Half::Effort, Some("8@u")), Plan::RefuseUnscoped);

    let c = chosen(); // new start never got it
    assert_eq!(plan(&c, Half::Effort, Some("8@u")), Plan::LocalOnly);
    assert_eq!(plan(&c, Half::Model, Some("8@u")), Plan::LocalOnly);
}

#[test]
fn unscoped_on_this_runtime_refuses_and_keeps_the_choice() {
    let mut c = chosen();
    c.effort_scoped_at = None;
    assert_eq!(plan(&c, Half::Effort, Some(NOW)), Plan::RefuseUnscoped);
    let mut app = app_with(c);
    apply(&mut app, Half::Effort, Plan::RefuseUnscoped, None);
    assert_eq!(app.choice.effort, Some(Effort::Low));
    assert!(
        last_line(&app).contains("won't clear"),
        "{}",
        last_line(&app)
    );
}

#[test]
fn a_successful_clear_keeps_the_other_half() {
    let mut app = app_with(chosen());
    apply(
        &mut app,
        Half::Model,
        Plan::Dial,
        Some(Sent::Held(scoped())),
    );
    assert_eq!(app.choice.model_ref, None);
    assert_eq!(app.choice.effort, Some(Effort::Low), "effort untouched");
    assert!(last_line(&app).contains("model → agent default"));

    apply(
        &mut app,
        Half::Effort,
        Plan::Dial,
        Some(Sent::Held(scoped())),
    );
    assert_eq!(app.choice.effort, None);
    assert_eq!(app.choice.effort_scoped_at, None);
}

#[test]
fn local_only_resets_without_a_reply() {
    let mut app = app_with(chosen());
    apply(&mut app, Half::Effort, Plan::LocalOnly, None);
    assert_eq!(app.choice.effort, None);
    assert_eq!(app.choice.model_ref.as_deref(), Some("fast"));
}

#[test]
fn a_failed_dial_keeps_the_choice() {
    let mut app = app_with(chosen());
    apply(
        &mut app,
        Half::Model,
        Plan::Dial,
        Some(Sent::Failed("socket closed".into())),
    );
    assert_eq!(app.choice.model_ref.as_deref(), Some("fast"));
    assert!(last_line(&app).contains("socket closed"));
}

#[test]
fn an_agent_wide_reply_keeps_the_choice_and_says_so() {
    let mut app = app_with(chosen());
    apply(
        &mut app,
        Half::Model,
        Plan::Dial,
        Some(Sent::Held(json!({}))),
    );
    assert_eq!(app.choice.model_ref.as_deref(), Some("fast"));
    apply(
        &mut app,
        Half::Effort,
        Plan::Dial,
        Some(Sent::Held(json!({}))),
    );
    assert_eq!(app.choice.effort, Some(Effort::Low));
    assert!(last_line(&app).contains("agent-wide"));
}
