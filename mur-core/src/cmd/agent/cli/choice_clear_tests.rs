use super::*;
use crate::cmd::agent::cli::app::Severity;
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
    // There is no `mur agent model` command: the model half must not point
    // at one, but at the way a saved model is actually changed.
    let save = bad_combo("model", None, true).unwrap();
    assert!(!save.contains("mur agent model"), "{save}");
    assert!(save.contains("/model <name> --save"), "{save}");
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

/// Re-review Critical: the runtime may be swapped for an older build between
/// `plan` and the dial. The params alone must keep that from widening: an
/// old runtime parses `level` as an effort, so it must not be null (= clear
/// the agent) and must not be a real level.
#[test]
fn the_effort_clear_cannot_be_read_as_an_agent_wide_clear() {
    let level = SessionChoice::default().clear_effort_params()["level"].clone();
    let word = level.as_str().expect("a string, never null");
    assert!(
        word.parse::<Effort>().is_err(),
        "{word} must not be a level"
    );
}

/// Re-review Important: a resend that passed its generation check must not
/// land after a clear. With a turn mid-resend, the clear waits for it; the
/// turn readied before the clear then resends nothing.
#[test]
fn a_clear_waits_for_a_resend_in_flight_and_outdates_it() {
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};

    let mut c = SessionChoice::default();
    c.effort = Some(Effort::Low);
    let order = Arc::new(Mutex::new(Vec::<&str>::new()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();

    // Turn A: stale effort, its resend parks inside the send.
    let a = c.prepare_for_test(Some("7@t"));
    let o = Arc::clone(&order);
    let turn = std::thread::spawn(move || {
        let send = |_: &str, _: Value| {
            entered_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            o.lock().unwrap().push("resend");
            Ok(())
        };
        a.run_with(json!({}), send, Ok, |_| {}).unwrap();
    });
    entered_rx.recv().unwrap();

    // The clear starts while A is mid-send: it must not dial until A is done.
    let guard = c.clear_guard();
    let o = Arc::clone(&order);
    let clear = std::thread::spawn(move || guard.exclusive(|| o.lock().unwrap().push("clear")));
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        order.lock().unwrap().is_empty(),
        "clear ran during a resend"
    );
    go_tx.send(()).unwrap();
    turn.join().unwrap();
    clear.join().unwrap();
    assert_eq!(*order.lock().unwrap(), ["resend", "clear"]);

    // Turn B readied before the clear finished: its snapshot is outdated.
    let b = c.prepare_for_test(Some("7@t"));
    c.clear_guard().exclusive(|| ());
    let resent = std::cell::Cell::new(false);
    let send = |_: &str, _: Value| {
        resent.set(true);
        Ok(())
    };
    b.run_with(json!({}), send, Ok, |_| {}).unwrap();
    assert!(
        !resent.get(),
        "an outdated turn put the cleared choice back"
    );
}

/// A clear that finds the runtime not holding the choice must not decide
/// `LocalOnly` beside a resend still putting it there: planned under the
/// resend lock, it sees the resend's result and dials. Both halves.
#[test]
fn a_clear_planned_beside_a_resend_sees_what_it_put_on_the_runtime() {
    use std::sync::mpsc;

    for half in [Half::Model, Half::Effort] {
        let mut c = SessionChoice::default();
        match half {
            Half::Model => c.model_ref = Some("m".into()),
            Half::Effort => c.effort = Some(Effort::Low),
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let a = c.prepare_for_test(Some("7@t"));
        let turn = std::thread::spawn(move || {
            let send = |_: &str, _: Value| {
                entered_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                Ok(())
            };
            a.run_with(json!({}), send, Ok, |_| {}).unwrap();
        });
        entered_rx.recv().unwrap();

        // Mid-resend the runtime does not hold it yet: a lock-free plan
        // would say LocalOnly.
        assert_eq!(plan(&c, half, Some("7@t")), Plan::LocalOnly);
        let (guard, snap) = (c.clear_guard(), c.clone());
        let clear = std::thread::spawn(move || {
            guard.exclusive(|| {
                decide(
                    &snap,
                    half,
                    || Some("7@t".into()),
                    || Ok(json!({ SCOPE_KEY: SCOPE_SESSION })),
                )
            })
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        go_tx.send(()).unwrap();
        turn.join().unwrap();
        let (p, sent) = clear.join().unwrap();
        // Effort held by a start that never confirmed session scope is
        // refused rather than sent — still not a silent LocalOnly.
        let want = match half {
            Half::Model => Plan::Dial,
            Half::Effort => Plan::RefuseUnscoped,
        };
        assert_eq!(p, want, "{half:?}");
        assert_eq!(sent.is_some(), want == Plan::Dial);
    }
}

/// Review follow-up: a runtime with no session support at all. Its reply to a
/// model clear carries no `scope`, and it rejects the effort clear word
/// outright — both must keep the window's choice, never reset it locally.
#[test]
fn a_runtime_without_sessions_never_clears_the_window_choice() {
    for half in [Half::Model, Half::Effort] {
        let c = chosen();
        let (p, sent) = decide(
            &c,
            half,
            || Some(NOW.into()),
            // What such a runtime really answers, as `dial_method` reports
            // it: a null `model_ref` is a missing field, and the clear word
            // is not a level (the error is `Effort`'s own parse error).
            || match half {
                Half::Model => Err(anyhow::anyhow!(
                    r#"agent 'coder' returned error: {{"code":-32602,"message":"invalid params: {MISSING_MODEL_REF}"}}"#
                )),
                Half::Effort => Err(anyhow::anyhow!(
                    "{}",
                    CLEAR_LEVEL.parse::<Effort>().unwrap_err()
                )),
            },
        );
        assert_eq!(p, Plan::Dial, "{half:?}");
        let mut app = app_with(c);
        apply(&mut app, half, p, sent);
        assert_eq!(app.choice.model_ref.as_deref(), Some("fast"), "{half:?}");
        assert_eq!(app.choice.effort, Some(Effort::Low), "{half:?}");
        let line = last_line(&app);
        let want = match half {
            Half::Model => "predates `/model --clear`",
            Half::Effort => "predates `/effort --clear`",
        };
        assert!(line.contains(want), "{half:?}: {line}");
        assert!(line.contains("mur agent restart"), "{half:?}: {line}");
    }
}

/// Review follow-up: a runtime WITH sessions but from before the clear word
/// (it answers `scope: session`, so the dial goes out) rejects `"default"`.
/// The choice is kept and the user is told to restart, not just shown an error.
#[test]
fn a_session_runtime_that_predates_the_clear_word_asks_for_a_restart() {
    let c = chosen();
    let mut app = app_with(c);
    apply(
        &mut app,
        Half::Effort,
        Plan::Dial,
        Some(Sent::Failed(CLEAR_LEVEL.parse::<Effort>().unwrap_err())),
    );
    assert_eq!(app.choice.effort, Some(Effort::Low));
    let line = last_line(&app);
    assert!(line.contains("mur agent restart"), "{line}");
}

fn last_severity(app: &App) -> Severity {
    app.messages.last().expect("a line was pushed").severity
}

/// A clear that did not happen is a failed command: each such path must
/// render as an error, not an ordinary notice.
#[test]
fn a_clear_that_did_not_happen_is_an_error() {
    let failures: [(Half, Option<Sent>); 3] = [
        // An agent that predates per-window switching answers unscoped.
        (Half::Model, Some(Sent::Held(json!({})))),
        // The dial itself failed.
        (Half::Model, Some(Sent::Failed("socket closed".into()))),
        // The dial never answered.
        (Half::Effort, None),
    ];
    for (half, sent) in failures {
        let what = format!("{half:?} {sent:?}");
        let mut app = app_with(chosen());
        apply(&mut app, half, Plan::Dial, sent);
        assert_eq!(last_severity(&app), Severity::Error, "{what}");
    }
}

/// The informational outcomes stay ordinary notices.
#[test]
fn a_clear_with_nothing_to_do_or_done_is_a_notice() {
    let mut app = app_with(SessionChoice::default());
    apply(&mut app, Half::Model, Plan::AlreadyDefault, None);
    assert_eq!(last_severity(&app), Severity::Info);

    let mut app = app_with(chosen());
    apply(&mut app, Half::Effort, Plan::LocalOnly, None);
    assert_eq!(last_severity(&app), Severity::Info);
}
