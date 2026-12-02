//! Background `!cmd` jobs: launch, detach and finish glue (`jobs_cmd`).

use super::super::*;

/// Begin a foreground command on pid 0 and detach it; returns its generation.
fn start_job(app: &mut App, cmd: &str) -> u64 {
    let (c_tx, _c_rx) = tokio::sync::oneshot::channel();
    let gen_id = app.shell.begin(0, c_tx).expect("slot");
    app.begin_shell(cmd);
    jobs_cmd::detach_foreground(app).expect("detached");
    gen_id
}

/// Detach: the foreground frees, the task is NOT cancelled, later output
/// lands in the job, and a new !cmd may start.
#[tokio::test]
async fn detach_moves_the_running_command_into_a_job() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let (c_tx, mut c_rx) = tokio::sync::oneshot::channel();
    let gen_id = app.shell.begin(0, c_tx).unwrap();
    app.begin_shell("cargo build");
    app.append_shell_output("Compiling a\n");
    let id = jobs_cmd::detach_foreground(&mut app).expect("detached");
    assert!(app.shell.is_idle() && app.live_shell.is_none());
    assert!(c_rx.try_recv().is_err(), "the task keeps running");
    handle_stream(
        &mut app,
        StreamMsg::ShellOutput {
            gen_id,
            chunk: "Compiling b\n".into(),
        },
        &tx,
    );
    let job = app.jobs.get(id).unwrap();
    assert!(job.tail.contains("Compiling a") && job.tail.contains("Compiling b"));
}

#[tokio::test]
async fn detach_with_nothing_running_says_so() {
    let mut app = App::test_fixture();
    assert!(jobs_cmd::detach_foreground(&mut app).is_err());
}

#[tokio::test]
async fn argv_cards_cannot_be_detached() {
    let mut app = App::test_fixture();
    let (c_tx, _c) = tokio::sync::oneshot::channel();
    app.shell.begin(0, c_tx).unwrap();
    app.begin_shell_card("/deep-research x");
    assert!(jobs_cmd::detach_foreground(&mut app).is_err());
    assert!(app.shell.is_running(), "untouched");
}

/// Idle source agent: no turn opens; the block is queued and rides the next send.
#[tokio::test]
async fn idle_completion_queues_and_rides_the_next_message() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let gen_id = start_job(&mut app, "make");
    handle_stream(
        &mut app,
        StreamMsg::ShellDone {
            gen_id,
            cmd: "make".into(),
            end: shell::ShellEnd::Exited(0),
        },
        &tx,
    );
    assert!(!app.streaming, "no turn was opened");
    assert_eq!(app.jobs.queued_for(app.session_epoch, None), 1);
    assert!(
        app.messages
            .iter()
            .any(|m| m.role == Role::Shell && m.text.starts_with("$ make"))
    );
    app.set_input("what broke?");
    submit(&mut app, &tx).await;
    let text = app.inflight_params.as_ref().unwrap()["message"]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        text.contains("[shell command the user ran locally]\n$ make"),
        "{text}"
    );
    assert!(text.ends_with("what broke?"), "{text}");
    let cur = app.channel.as_ref().map(|c| c.id.clone());
    assert_eq!(app.jobs.queued_for(app.session_epoch, cur.as_deref()), 0);
}

/// Busy source agent: steer, never a second turn.
#[tokio::test]
async fn busy_completion_steers_the_live_turn() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let gen_id = start_job(&mut app, "make");
    app.streaming = true;
    app.current_task_id = Some("t-1".into());
    handle_stream(
        &mut app,
        StreamMsg::ShellDone {
            gen_id,
            cmd: "make".into(),
            end: shell::ShellEnd::Exited(1),
        },
        &tx,
    );
    assert!(
        app.messages
            .iter()
            .any(|m| m.text.starts_with("↗ steering: $ make"))
    );
    assert_eq!(app.jobs.queued_for(app.session_epoch, None), 0);
}

/// Switched away: the card is written to the SOURCE channel, not the open one,
/// and the output waits for that channel.
#[tokio::test]
async fn completion_after_a_channel_switch_goes_home() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    app.begin_user_turn("hi"); // materialise channel A
    let a = app.channel.as_ref().unwrap().id.clone();
    let gen_id = start_job(&mut app, "make");
    app.start_new_session(Session::create(&app.home, &app.agent).unwrap());
    app.begin_user_turn("other"); // channel B
    handle_stream(
        &mut app,
        StreamMsg::ShellDone {
            gen_id,
            cmd: "make".into(),
            end: shell::ShellEnd::Exited(0),
        },
        &tx,
    );
    assert!(
        app.messages.iter().all(|m| m.role != Role::Shell),
        "nothing drawn in B"
    );
    let a_events = mur_channel::ChannelService::open(&app.home)
        .unwrap()
        .load_events(&a)
        .unwrap();
    assert!(a_events.iter().any(|e| {
        e.payload["text"]
            .as_str()
            .is_some_and(|t| t.starts_with("$ make"))
    }));
    let b = app.channel.as_ref().unwrap().id.clone();
    assert_eq!(app.jobs.queued_for(app.session_epoch, Some(&b)), 0);
    assert_eq!(app.jobs.queued_for(0, Some(&a)), 1);
}

/// The 9th background launch is refused before spawning.
#[tokio::test]
async fn ninth_background_launch_is_refused() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    for i in 0..shell::MAX_JOBS {
        start_job(&mut app, &format!("j{i}"));
    }
    jobs_cmd::launch(&mut app, "sleep 1", true, &tx).await;
    assert_eq!(app.jobs.len(), shell::MAX_JOBS);
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("8 jobs running — /kill one first")
    );
}
