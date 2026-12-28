use super::*;

fn live(id: &str) -> Arc<TaskRegistry> {
    let r = Arc::new(TaskRegistry::default());
    r.begin(id, None, TaskState::Working);
    r
}

fn relay(r: &Arc<TaskRegistry>, id: &str) -> TaskRelay {
    r.subs.claim(id);
    TaskRelay {
        registry: r.clone(),
        id: id.to_string(),
    }
}

fn next(rx: &mut mpsc::Receiver<TaskEvent>) -> Option<TaskEvent> {
    rx.try_recv().ok()
}

#[test]
fn an_unknown_or_ended_task_is_refused() {
    let r = live("t1");
    assert_eq!(r.subscribe("nope").err(), Some(SubscribeRefusal::NotFound));
    r.transition("t1", TaskState::Completed);
    assert_eq!(
        r.subscribe("t1").err(),
        Some(SubscribeRefusal::Ended(TaskState::Completed))
    );
}

#[test]
fn the_record_returned_is_the_state_at_subscribe_time() {
    let r = live("t1");
    r.park("t1");
    let (rec, _rx) = r.subscribe("t1").expect("live");
    assert_eq!(rec.state, TaskState::InputRequired);
}

#[test]
fn without_a_relay_the_registry_publishes_park_resume_and_the_end() {
    let r = live("t1");
    let (_, mut rx) = r.subscribe("t1").unwrap();
    r.park("t1");
    r.resume("t1");
    r.transition("t1", TaskState::Failed);
    assert!(matches!(
        next(&mut rx),
        Some(TaskEvent::State(TaskState::InputRequired))
    ));
    assert!(matches!(
        next(&mut rx),
        Some(TaskEvent::State(TaskState::Working))
    ));
    assert!(matches!(
        next(&mut rx),
        Some(TaskEvent::End {
            state: TaskState::Failed,
            ..
        })
    ));
    assert!(next(&mut rx).is_none(), "nothing after the end");
}

#[test]
fn a_relayed_task_is_ended_by_the_relay_not_overtaken_by_the_registry() {
    let r = live("t1");
    let (_, mut rx) = r.subscribe("t1").unwrap();
    let relay = relay(&r, "t1");
    // The registry stays quiet: the forwarder orders these with its deltas.
    r.park("t1");
    assert!(
        next(&mut rx).is_none(),
        "registry must not publish a relayed park"
    );
    relay.publish(TaskEvent::Delta(crate::llm::StreamDelta {
        text: "hi".into(),
        thinking: false,
    }));
    r.transition("t1", TaskState::Completed);
    assert!(matches!(next(&mut rx), Some(TaskEvent::Delta(_))));
    assert!(next(&mut rx).is_none(), "the end waits for the relay");
    drop(relay);
    assert!(matches!(
        next(&mut rx),
        Some(TaskEvent::End {
            state: TaskState::Completed,
            ..
        })
    ));
}

#[test]
fn a_relay_dropped_mid_turn_hands_the_end_back_to_the_registry() {
    let r = live("t1");
    let (_, mut rx) = r.subscribe("t1").unwrap();
    drop(relay(&r, "t1"));
    assert!(next(&mut rx).is_none());
    r.park("t1");
    assert!(matches!(
        next(&mut rx),
        Some(TaskEvent::State(TaskState::InputRequired))
    ));
    r.transition("t1", TaskState::Cancelled);
    assert!(matches!(
        next(&mut rx),
        Some(TaskEvent::End {
            state: TaskState::Cancelled,
            ..
        })
    ));
}

#[test]
fn a_subscriber_that_falls_behind_is_dropped_without_an_end() {
    let r = live("t1");
    let (_, mut slow) = r.subscribe("t1").unwrap();
    let relay = relay(&r, "t1");
    for _ in 0..=SUBSCRIBER_CAP {
        relay.publish(TaskEvent::State(TaskState::Working));
    }
    r.transition("t1", TaskState::Completed);
    drop(relay);
    let mut got = 0;
    let closed = loop {
        match slow.try_recv() {
            Ok(ev) => {
                assert!(
                    !matches!(ev, TaskEvent::End { .. }),
                    "a dropped subscriber gets no end"
                );
                got += 1;
            }
            Err(e) => break e,
        }
    };
    assert_eq!(got, SUBSCRIBER_CAP);
    assert_eq!(
        closed,
        mpsc::error::TryRecvError::Disconnected,
        "its queue is closed so the caller can resubscribe"
    );
}

/// The next turn under the id drops what the last one spent, possibly before
/// a subscriber reads its end event.
#[test]
fn the_end_carries_the_spend_even_once_the_id_is_reused() {
    let spent = serde_json::json!({ "input_tokens": 7 });
    for relayed in [false, true] {
        let r = live("t1");
        let (_, mut rx) = r.subscribe("t1").unwrap();
        let relay = relayed.then(|| relay(&r, "t1"));
        r.usage.insert("t1", spent.clone());
        r.transition("t1", TaskState::Completed);
        drop(relay);
        r.begin("t1", None, TaskState::Working);
        r.usage.remove("t1");
        let Some(TaskEvent::End { state, usage }) = next(&mut rx) else {
            panic!("no end event (relayed: {relayed})");
        };
        assert_eq!(state, TaskState::Completed);
        assert_eq!(usage.as_ref(), Some(&spent), "relayed: {relayed}");
    }
}
