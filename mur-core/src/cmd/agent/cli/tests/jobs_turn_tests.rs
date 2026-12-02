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

fn ctrl(c: char) -> Event {
    Event::Key(crossterm::event::KeyEvent {
        code: KeyCode::Char(c),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    })
}

/// Ctrl+B keeps its cursor-back meaning until a `!cmd` is running.
#[tokio::test]
async fn ctrl_b_detaches_only_while_a_bang_command_runs() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    app.set_input("abc");
    handle_event(&mut app, ctrl('b'), &tx).await;
    assert_eq!(app.input.cursor(), (0, 2), "idle: Ctrl+B stays cursor-back");
    assert!(app.jobs.is_empty());
    let (c, _r) = tokio::sync::oneshot::channel();
    app.shell.begin(0, c).unwrap();
    app.begin_shell("sleep 9");
    handle_event(&mut app, ctrl('b'), &tx).await;
    assert_eq!(app.jobs.len(), 1);
    assert!(app.live_shell.is_none() && app.shell.is_idle());
}

/// Ctrl+C stops the foreground, then cancels the turn — never a job.
#[tokio::test]
async fn ctrl_c_never_reaches_background_jobs() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let (jt, mut jr) = tokio::sync::oneshot::channel();
    let g = app.shell.alloc_gen();
    let origin = jobs_cmd::origin_now(&app);
    app.jobs
        .insert(
            shell::Detached {
                gen_id: g,
                pid: 0,
                cancel: jt,
            },
            "build".into(),
            std::time::Instant::now(),
            String::new(),
            origin,
            None,
        )
        .unwrap();
    let (ft, _fr) = tokio::sync::oneshot::channel();
    app.shell.begin(0, ft).unwrap();
    app.begin_shell("sleep 9");
    handle_ctrl_c(&mut app, &tx); // stops the foreground
    app.streaming = true;
    app.current_task_id = Some("t".into());
    handle_ctrl_c(&mut app, &tx); // cancels the turn
    assert!(jr.try_recv().is_err(), "the job was never signalled");
    assert_eq!(app.jobs.len(), 1);
}

/// `!cmd &` goes straight to the job table; the foreground stays free.
#[tokio::test]
async fn trailing_ampersand_starts_a_job() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    app.set_input("!sleep 30 &");
    submit(&mut app, &tx).await;
    assert_eq!(app.jobs.len(), 1);
    assert!(app.live_shell.is_none() && app.shell.is_idle());
    app.jobs.kill_all_now();
}

/// A command that needs the real terminal can't be backgrounded.
#[tokio::test]
async fn interactive_command_with_ampersand_is_refused() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    app.set_input("!mur browser auth &");
    submit(&mut app, &tx).await;
    assert!(app.jobs.is_empty() && app.pending_handover.is_none());
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("run it without &")
    );
}

/// The busy note names the new escape hatch.
#[tokio::test]
async fn busy_note_offers_ctrl_b() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    let (c, _r) = tokio::sync::oneshot::channel();
    app.shell.begin(0, c).unwrap();
    app.begin_shell("sleep 9");
    app.set_input("!ls");
    submit(&mut app, &tx).await;
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("Ctrl+B to background it")
    );
}

#[tokio::test]
async fn quit_with_running_jobs_confirms_once() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    start_job(&mut app, "build");
    request_quit(&mut app, &tx);
    assert!(!app.should_quit);
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("1 job running — quit kills it")
    );
    request_quit(&mut app, &tx);
    assert!(
        app.should_quit,
        "confirmed; Task 11's teardown kills the groups"
    );
}

/// Any other key disarms the confirmation; the next quit warns again.
#[tokio::test]
async fn other_key_disarms_the_jobs_quit() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    start_job(&mut app, "build");
    handle_event(&mut app, ctrl('d'), &tx).await;
    assert!(app.jobs_quit_armed_at.is_some());
    handle_event(&mut app, ctrl('u'), &tx).await;
    assert!(app.jobs_quit_armed_at.is_none());
    handle_event(&mut app, ctrl('d'), &tx).await;
    assert!(
        !app.should_quit,
        "disarmed: warns again instead of quitting"
    );
}

/// The Ctrl+C double press is a quit too, and asks the same way.
#[tokio::test]
async fn ctrl_c_double_press_confirms_with_jobs() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture();
    start_job(&mut app, "build");
    handle_ctrl_c(&mut app, &tx);
    handle_ctrl_c(&mut app, &tx);
    assert!(!app.should_quit, "jobs warn first");
    handle_ctrl_c(&mut app, &tx);
    handle_ctrl_c(&mut app, &tx);
    assert!(app.should_quit);
}
