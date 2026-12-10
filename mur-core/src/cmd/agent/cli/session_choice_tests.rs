use super::*;

/// Review finding: a runtime that ignores the session id switched the
/// whole agent while murmur still printed "this window".
#[test]
fn a_reply_without_session_scope_is_reported_as_agent_wide() {
    let here = applied_where(&json!({ SCOPE_KEY: SCOPE_SESSION }), "coder");
    assert!(here.starts_with("this window"), "{here}");
    let agent_wide = json!({ SCOPE_KEY: mur_common::session_choice::SCOPE_AGENT });
    for reply in [json!({ "model_ref": "fast" }), agent_wide, Value::Null] {
        let all = applied_where(&reply, "coder");
        assert!(all.starts_with("EVERY window"), "{reply}: {all}");
        assert!(all.contains("mur agent restart coder"), "{all}");
    }
}

#[test]
fn every_window_gets_its_own_id() {
    assert_ne!(SessionChoice::default().id, SessionChoice::default().id);
}

#[test]
fn tag_adds_the_session_id() {
    let c = SessionChoice::default();
    let mut p = json!({"message": {}});
    c.tag(&mut p);
    assert_eq!(p[SESSION_PARAM], json!(c.id));
}

#[test]
fn stale_only_when_something_was_chosen_and_the_runtime_changed() {
    let mut c = SessionChoice::default();
    assert_eq!(c.stale(Some("1@t")), (false, false), "nothing chosen");
    c.model_ref = Some("fast".into());
    assert_eq!(c.stale(Some("1@t")), (true, false), "never sent");
    c.applied().model = Some("1@t".into());
    assert_eq!(c.stale(Some("1@t")), (false, false), "same runtime");
    assert_eq!(c.stale(Some("2@u")), (true, false), "restarted");
    assert_eq!(c.stale(None), (false, false), "not running");
}

/// Review finding: after a restart, setting only `/model` again marked
/// the whole choice applied and the effort was never resent.
#[test]
fn re_setting_one_half_after_a_restart_still_resends_the_other() {
    let c = SessionChoice {
        model_ref: Some("fast".into()),
        effort: Some(Effort::Low),
        ..Default::default()
    };
    {
        let mut a = c.applied();
        a.model = Some("1@t".into());
        a.effort = Some("1@t".into());
    }
    // Runtime restarted as 2@u; the user runs `/model` only.
    c.applied().model = Some("2@u".into());
    assert_eq!(c.stale(Some("2@u")), (false, true));
}

#[test]
fn clearing_a_half_forgets_it_and_its_applied_marker() {
    let mut c = both();
    c.effort_scoped_at = Some("1@t".into());
    c.applied().model = Some("1@t".into());
    c.applied().effort = Some("1@t".into());
    c.clear_model();
    assert_eq!(c.model_ref, None);
    assert_eq!(c.applied().model, None);
    assert_eq!(c.effort, Some(Effort::Low), "the other half stays");
    c.clear_effort();
    assert_eq!(c.effort, None);
    assert_eq!(c.effort_scoped_at, None);
    assert_eq!(c.applied().effort, None);
    assert_eq!(c.stale(Some("1@t")), (false, false), "nothing to resend");
}

#[test]
fn clear_params_carry_each_halfs_clear_value_and_the_session_id() {
    let c = SessionChoice::default();
    assert_eq!(
        c.clear_model_params(),
        json!({ "model_ref": null, SESSION_PARAM: c.id })
    );
    assert_eq!(
        c.clear_effort_params(),
        json!({ "level": CLEAR_LEVEL, SESSION_PARAM: c.id })
    );
}

type Sent = std::cell::RefCell<Vec<(String, Value)>>;

fn both() -> SessionChoice {
    SessionChoice {
        model_ref: Some("fast".into()),
        effort: Some(Effort::Low),
        ..Default::default()
    }
}

fn turn_params(c: &SessionChoice) -> Value {
    let mut p = json!({"message": {}});
    c.tag(&mut p);
    p[EXPECT_PARAM] = c.expectation();
    p
}

fn mismatch() -> anyhow::Error {
    anyhow::anyhow!("agent 'a' returned error: {{\"message\":\"{MISMATCH_MARKER}: x\"}}")
}

#[test]
fn a_turn_states_what_the_window_expects() {
    let c = SessionChoice {
        model_ref: Some("fast".into()),
        ..Default::default()
    };
    let p = turn_params(&c);
    assert_eq!(p[EXPECT_PARAM][EXPECT_MODEL], json!("fast"));
    assert_eq!(p[EXPECT_PARAM][EXPECT_EFFORT], Value::Null);
}

/// Review finding: the choice was marked applied before the resend ran,
/// so one failure meant every later turn silently ran without it.
#[test]
fn a_failed_resend_is_retried_and_a_successful_one_is_not() {
    let c = both();
    let turns: Sent = Default::default();
    let notes = std::cell::RefCell::new(Vec::new());
    let dial_turn = |p: Value| {
        turns.borrow_mut().push(("message/send".into(), p));
        Ok(Value::Null)
    };

    let send = |method: &str, _: Value| match method {
        "model/set" => anyhow::bail!("socket closed"),
        _ => Ok(()),
    };
    let sync = c.turn_sync(Some("2@u".into()));
    let p = turn_params(&c);
    sync.run_with(p, send, dial_turn, |n| notes.borrow_mut().push(n))
        .unwrap();
    assert!(notes.borrow()[0].contains("model fast"));
    assert!(
        turns.borrow()[0].1.get(EXPECT_PARAM).is_none(),
        "told the user, so the turn must run rather than be refused"
    );
    assert_eq!(
        c.stale(Some("2@u")),
        (true, false),
        "model retried, effort done"
    );

    let sent: Sent = Default::default();
    let send = |method: &str, p: Value| {
        sent.borrow_mut().push((method.to_string(), p));
        Ok(())
    };
    let sync = c.turn_sync(Some("2@u".into()));
    sync.run_with(turn_params(&c), send, dial_turn, |n| {
        notes.borrow_mut().push(n)
    })
    .unwrap();
    assert_eq!(notes.borrow().len(), 1, "no new note");
    assert_eq!(sent.borrow().len(), 1, "only the failed half is resent");
    assert_eq!(sent.borrow()[0].0, "model/set");
    assert_eq!(sent.borrow()[0].1[SESSION_PARAM], json!(c.id));
    assert!(turns.borrow()[1].1.get(EXPECT_PARAM).is_some());
    assert_eq!(c.stale(Some("2@u")), (false, false));
}

/// Review finding: an evicted window, or one whose older resend landed
/// after a newer choice, ran on a setting its menu did not show. The
/// runtime now refuses such a turn; the whole choice is sent again and
/// the turn replayed.
#[test]
fn a_refused_turn_resends_the_whole_choice_and_replays() {
    let c = SessionChoice {
        effort: Some(Effort::High),
        ..Default::default()
    };
    c.applied().effort = Some("1@t".into()); // believed held: nothing stale
    let sent: Sent = Default::default();
    let send = |method: &str, p: Value| {
        sent.borrow_mut().push((method.to_string(), p));
        Ok(())
    };
    let mut calls = 0;
    let dial_turn = |p: Value| {
        calls += 1;
        if calls == 1 {
            return Err(mismatch());
        }
        Ok(p)
    };
    let mut notes = Vec::new();
    let sync = c.turn_sync(Some("1@t".into()));
    let replayed = sync
        .run_with(turn_params(&c), send, dial_turn, |n| notes.push(n))
        .unwrap();

    assert!(notes.is_empty(), "healed: nothing to tell the user");
    assert!(replayed.get(EXPECT_PARAM).is_some(), "replay still checks");
    let sent = sent.borrow();
    assert_eq!(sent.len(), 2);
    // The half this window did not choose is cleared, not skipped: the
    // runtime may hold a stale value for it.
    assert_eq!(sent[0].0, "model/set");
    assert_eq!(sent[0].1["model_ref"], Value::Null);
    assert_eq!(sent[1].0, "effort/set");
    assert_eq!(sent[1].1["level"], json!("high"));
}

#[test]
fn a_refusal_that_cannot_be_healed_runs_the_turn_with_a_note() {
    let c = both();
    {
        let mut a = c.applied();
        a.model = Some("1@t".into());
        a.effort = Some("1@t".into());
    }
    let send = |_: &str, _: Value| anyhow::bail!("socket closed");
    let mut calls = 0;
    let dial_turn = |p: Value| {
        calls += 1;
        if p.get(EXPECT_PARAM).is_some() {
            return Err(mismatch());
        }
        Ok(p)
    };
    let mut notes = Vec::new();
    let sync = c.turn_sync(Some("1@t".into()));
    sync.run_with(turn_params(&c), send, dial_turn, |n| notes.push(n))
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("runs without it"));
    assert_eq!(calls, 2);
    assert_eq!(c.stale(Some("1@t")), (true, true), "both retried next");
}

#[test]
fn a_choice_the_runtime_keeps_dropping_runs_the_turn_with_a_note() {
    let c = both();
    let send = |_: &str, _: Value| Ok(());
    let mut calls = 0;
    let dial_turn = |p: Value| {
        calls += 1;
        if p.get(EXPECT_PARAM).is_some() {
            return Err(mismatch());
        }
        Ok(p)
    };
    let mut notes = Vec::new();
    let sync = c.turn_sync(Some("1@t".into()));
    sync.run_with(turn_params(&c), send, dial_turn, |n| notes.push(n))
        .unwrap();
    assert_eq!(calls, 3, "sent, replayed, then run without the check");
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("runs without them"));
}

#[test]
fn any_other_turn_error_is_passed_through_untouched() {
    let c = both();
    let send = |_: &str, _: Value| -> Result<()> { panic!("nothing to resend") };
    let mut calls = 0;
    let dial_turn = |_: Value| -> Result<Value> {
        calls += 1;
        anyhow::bail!("socket closed")
    };
    let sync = c.turn_sync(None);
    let err = sync
        .run_with(turn_params(&c), send, dial_turn, |_| {})
        .unwrap_err();
    assert_eq!(err.to_string(), "socket closed");
    assert_eq!(calls, 1);
}

/// Review finding: a turn readied before `/model --clear` must not put
/// the cleared model back when the runtime refuses it as a mismatch.
#[test]
fn a_turn_readied_before_a_clear_does_not_resend_the_old_choice() {
    let mut c = both();
    c.applied().model = Some("1@t".into());
    c.applied().effort = Some("1@t".into());
    let sync = c.turn_sync(Some("1@t".into()));
    let p = turn_params(&c);
    c.clear_model();

    let sent: Sent = Default::default();
    let turns = std::cell::Cell::new(0);
    let dial_turn = |p: Value| {
        turns.set(turns.get() + 1);
        if p.get(EXPECT_PARAM).is_some() {
            Err(mismatch())
        } else {
            Ok(Value::Null)
        }
    };
    let send = |m: &str, p: Value| {
        sent.borrow_mut().push((m.into(), p));
        Ok(())
    };
    let mut notes = Vec::new();
    sync.run_with(p, send, dial_turn, |n| notes.push(n))
        .unwrap();
    assert!(
        sent.borrow().is_empty(),
        "nothing resent: {:?}",
        sent.borrow()
    );
    assert_eq!(
        turns.get(),
        2,
        "refused once, then run without the expectation"
    );
    assert!(notes[0].contains("changed while the turn"), "{notes:?}");
    assert_eq!(c.applied().model, None, "the clear stays recorded");
}

#[test]
fn a_turn_readied_after_the_change_still_resends() {
    let mut c = both();
    c.clear_model();
    let sync = c.turn_sync(Some("2@u".into()));
    let sent: Sent = Default::default();
    let send = |m: &str, p: Value| {
        sent.borrow_mut().push((m.into(), p));
        Ok(())
    };
    sync.run_with(turn_params(&c), send, |_| Ok(Value::Null), |_| {})
        .unwrap();
    assert_eq!(sent.borrow().len(), 1, "the effort half is resent");
    assert_eq!(sent.borrow()[0].0, "effort/set");
}
