//! Background `!cmd` jobs: launch, detach and finish glue (`jobs_cmd`).

use super::super::*;

/// Begin a foreground command on pid 0 and detach it; returns its generation.
fn start_job(app: &mut App, cmd: &str) -> u64 {
    start_job_with_pid(app, cmd, 0)
}

/// Like `start_job`, but the job carries `pid`, so a recorded signal says
/// which job it went to. Only ever probed (`kill(pid, 0)`) or recorded by the
/// signal hook, never delivered, so pick one that is not a live process.
fn start_job_with_pid(app: &mut App, cmd: &str, pid: u32) -> u64 {
    let (c_tx, _c_rx) = tokio::sync::oneshot::channel();
    let gen_id = app.shell.begin(pid, c_tx).expect("slot");
    app.begin_shell(cmd);
    jobs_cmd::detach_foreground(app).expect("detached");
    gen_id
}

/// Detach: the foreground frees, the task is NOT cancelled, later output
/// lands in the job, and a new !cmd may start.
#[tokio::test]
async fn detach_moves_the_running_command_into_a_job() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
    assert!(jobs_cmd::detach_foreground(&mut app).is_err());
}

#[tokio::test]
async fn argv_cards_cannot_be_detached() {
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
            .contains("8 jobs running — stop one first with /jobs kill N")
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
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
    let mut app = App::test_fixture_unpersisted();
    start_job(&mut app, "build");
    handle_ctrl_c(&mut app, &tx);
    handle_ctrl_c(&mut app, &tx);
    assert!(!app.should_quit, "jobs warn first");
    handle_ctrl_c(&mut app, &tx);
    handle_ctrl_c(&mut app, &tx);
    assert!(app.should_quit);
}

/// Put a job straight into the table (pid 0 is never signalled), with an
/// optional spool holding `spooled`. Returns its id, generation and the
/// receiving end of its cancel.
fn insert_job(
    app: &mut App,
    cmd: &str,
    tail: &str,
    spooled: Option<&str>,
) -> (u64, u64, tokio::sync::oneshot::Receiver<()>) {
    let (t, r) = tokio::sync::oneshot::channel();
    let gen_id = app.shell.alloc_gen();
    let spool = spooled.map(|text| {
        let p = app.home.join(format!("{gen_id}.log"));
        std::fs::write(&p, text).unwrap();
        p
    });
    let origin = jobs_cmd::origin_now(app);
    let id = app
        .jobs
        .insert(
            shell::Detached {
                gen_id,
                pid: 0,
                cancel: t,
            },
            cmd.into(),
            std::time::Instant::now(),
            tail.into(),
            origin,
            spool,
        )
        .unwrap();
    (id, gen_id, r)
}

#[tokio::test]
async fn jobs_list_shows_every_job_with_its_channel_tag() {
    let mut app = App::test_fixture_unpersisted();
    insert_job(&mut app, "sleep 60", "", None);
    insert_job(&mut app, "cargo test", "", None);
    let text = jobs_cmd::list_text(&app, std::time::Instant::now());
    assert!(text.contains("[1]") && text.contains("sleep 60"), "{text}");
    assert!(
        text.contains("[2]") && text.contains("cargo test"),
        "{text}"
    );
    assert_eq!(
        text.lines().filter(|l| l.contains('#')).count(),
        2,
        "source channel tag on every row: {text}"
    );
}

#[test]
fn jobs_list_when_empty_says_so() {
    let app = App::test_fixture_unpersisted();
    assert_eq!(
        jobs_cmd::list_text(&app, std::time::Instant::now()),
        "no background jobs"
    );
}

#[tokio::test]
async fn jobs_n_opens_the_spool_tail_in_the_overlay() {
    let mut app = App::test_fixture_unpersisted();
    let (id, _, _r) = insert_job(&mut app, "make", "", Some("hello\nworld\n"));
    jobs_cmd::open_view(&mut app, id).unwrap();
    assert!(app.overlay_open);
    assert!(app.overlay_text.as_deref().unwrap().contains("world"));
    let title = app.overlay_title.as_deref().unwrap();
    assert!(title.contains(".log") && title.contains("make"), "{title}");
}

#[tokio::test]
async fn jobs_n_on_a_finished_job_still_reads_its_spool() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    let (id, gen_id, _r) = insert_job(&mut app, "make", "", Some("built ok\n"));
    handle_stream(
        &mut app,
        StreamMsg::ShellDone {
            gen_id,
            cmd: "make".into(),
            end: shell::ShellEnd::Exited(0),
        },
        &tx,
    );
    assert!(app.jobs.is_empty());
    assert!(jobs_cmd::list_text(&app, std::time::Instant::now()).contains("1 finished"));
    jobs_cmd::open_view(&mut app, id).unwrap();
    assert!(app.overlay_text.as_deref().unwrap().contains("built ok"));
    assert!(jobs_cmd::open_view(&mut app, 9).is_err(), "unknown id");
}

#[tokio::test]
async fn fg_refuses_while_a_foreground_command_runs() {
    let mut app = App::test_fixture_unpersisted();
    insert_job(&mut app, "make", "", None);
    let (c, _r) = tokio::sync::oneshot::channel();
    app.shell.begin(0, c).unwrap();
    app.begin_shell("sleep 9");
    assert_eq!(
        jobs_cmd::foreground(&mut app, None).unwrap_err(),
        "a !command is already running in the foreground — Ctrl+B it first"
    );
    assert_eq!(app.jobs.len(), 1, "the job is untouched");
}

#[tokio::test]
async fn fg_rehomes_the_job_to_the_open_channel() {
    let mut app = App::test_fixture_unpersisted();
    let (id, gen_id, mut r) = insert_job(&mut app, "cargo build", "Compiling a\n", None);
    assert_eq!(jobs_cmd::foreground(&mut app, Some(id)), Ok(id));
    assert!(app.jobs.is_empty());
    assert!(app.shell.accepts(gen_id));
    let live = app.live_shell.as_ref().unwrap();
    assert!(live.text.starts_with("Compiling a"));
    assert!(live.detachable && live.cmd == "cargo build");
    assert!(r.try_recv().is_err(), "the process was not signalled");
}

#[tokio::test]
async fn fg_on_a_stopping_job_puts_it_back() {
    let mut app = App::test_fixture_unpersisted();
    let (id, _, _r) = insert_job(&mut app, "make", "", None);
    jobs_cmd::kill(&mut app, Some(id)).unwrap();
    assert_eq!(
        jobs_cmd::foreground(&mut app, Some(id)).unwrap_err(),
        format!("job {id} is stopping")
    );
    assert!(app.jobs.get(id).is_some() && app.shell.is_idle());
}

#[tokio::test]
async fn kill_fires_cancel_and_the_job_finishes_as_cancelled() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    let (id, gen_id, mut r) = insert_job(&mut app, "sleep 60", "", None);
    assert_eq!(jobs_cmd::kill(&mut app, None), Ok(id), "latest by default");
    assert_eq!(r.try_recv(), Ok(()), "cancel fired");
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains(&format!("[{id}] stopping"))
    );
    assert!(jobs_cmd::list_text(&app, std::time::Instant::now()).contains("stopping"));
    handle_stream(
        &mut app,
        StreamMsg::ShellDone {
            gen_id,
            cmd: "sleep 60".into(),
            end: shell::ShellEnd::Cancelled,
        },
        &tx,
    );
    assert!(app.jobs.is_empty());
    assert!(
        app.messages
            .iter()
            .any(|m| m.text.contains("job stopped — not sent to the agent"))
    );
    assert_eq!(app.jobs.queued_for(app.session_epoch, None), 0);
}

#[test]
fn kill_unknown_job_says_so() {
    let mut app = App::test_fixture_unpersisted();
    insert_job(&mut app, "make", "", None);
    assert_eq!(
        jobs_cmd::kill(&mut app, Some(9)).unwrap_err(),
        "no job 9 — /jobs to list"
    );
}

/// `/kill 1` out of shell habit names `/jobs kill 1` and stops nothing.
#[tokio::test]
async fn bare_kill_and_fg_only_point_at_jobs() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    let id = start_job(&mut app, "sleep 9");
    let kill = parse_slash(&format!("/kill {id}")).unwrap();
    handle_slash(&mut app, kill, &tx).await;
    assert_eq!(app.jobs.len(), 1, "a bare /kill must not stop the job");
    let last = &app.messages.last().unwrap().text;
    assert!(last.contains(&format!("/jobs kill {id}")), "{last}");
    handle_slash(&mut app, parse_slash("/fg").unwrap(), &tx).await;
    assert!(app.live_shell.is_none(), "a bare /fg must not foreground");
    assert!(app.messages.last().unwrap().text.contains("/jobs fg"));
}

#[tokio::test]
async fn slash_bg_and_clear_leave_jobs_running() {
    let (tx, _rx) = mpsc::channel(16);
    let mut app = App::test_fixture_unpersisted();
    let (c, mut r) = tokio::sync::oneshot::channel();
    app.shell.begin(0, c).unwrap();
    app.begin_shell("sleep 9");
    handle_slash(&mut app, SlashCmd::Bg, &tx).await;
    assert_eq!(app.jobs.len(), 1);
    handle_slash(&mut app, SlashCmd::Clear, &tx).await;
    assert_eq!(app.jobs.len(), 1);
    assert!(r.try_recv().is_err(), "/clear does not stop a job");
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("1 background job still running — /jobs")
    );
}

/// Drain the stream until a freshly launched job prints its `ready` line.
async fn await_ready(rx: &mut mpsc::Receiver<StreamMsg>) {
    let mut out = String::new();
    while !out.contains("ready") {
        match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
            Ok(Some(StreamMsg::ShellOutput { chunk, .. })) => out.push_str(&chunk),
            Ok(Some(_)) => {}
            other => panic!("job never got ready ({other:?}): {out:?}"),
        }
    }
}

/// Launch `cmd` as a real background job and wait for its `ready` line, so
/// any `trap` before it is armed before the test signals the group.
/// Returns the group pid.
#[cfg(unix)]
async fn launch_real(
    app: &mut App,
    cmd: &str,
    tx: &mpsc::Sender<StreamMsg>,
    rx: &mut mpsc::Receiver<StreamMsg>,
) -> u32 {
    // `sleep & wait`, not a bare `sleep`: a shell runs its trap only once
    // the foreground child returns, while `wait` is interrupted at once.
    jobs_cmd::launch(
        app,
        &format!("{cmd}; echo ready; sleep 30 & wait"),
        true,
        tx,
    )
    .await;
    let pids = app.jobs.pids();
    assert_eq!(pids.len(), 1, "one job started");
    await_ready(rx).await;
    pids[0]
}

/// A job that ignores TERM still dies: shutdown escalates to KILL after the
/// grace, and the session's spool directory goes with it.
#[cfg(unix)]
#[tokio::test]
async fn shutdown_terms_then_kills_and_removes_the_spool_dir() {
    let (tx, mut rx) = mpsc::channel(256);
    let mut app = App::test_fixture_unpersisted();
    let pid = launch_real(&mut app, "trap '' TERM", &tx, &mut rx).await;
    assert!(shell::pid_alive(pid));
    assert!(jobs_cmd::spool_dir(&app).exists());
    let t0 = std::time::Instant::now();
    jobs_cmd::shutdown(&mut app).await;
    let deadline = t0 + shell::KILL_GRACE + std::time::Duration::from_secs(1);
    while std::time::Instant::now() < deadline && shell::pid_alive(pid) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(!shell::pid_alive(pid), "group {pid} survived shutdown");
    assert!(!jobs_cmd::spool_dir(&app).exists());
}

#[tokio::test]
async fn shutdown_with_no_jobs_is_instant() {
    let mut app = App::test_fixture_unpersisted();
    let t0 = std::time::Instant::now();
    jobs_cmd::shutdown(&mut app).await;
    assert!(t0.elapsed() < shell::KILL_GRACE / 4);
}

/// What quit really sends: `shutdown`, then the `Drop` of the table it left
/// behind. Counted at the signal itself, so it holds on every host and does
/// not lean on timing (#2809). On Windows the one TERM is already a forced
/// `taskkill /F /T`, so a job must see exactly that and nothing from `Drop`.
/// On Unix the pre-#2809 sequence is unchanged, `Drop`'s backstop included.
#[tokio::test]
async fn quit_signals_each_job_once_on_windows_and_unix_is_unchanged() {
    // Distinct pids above any real `pid_max`, so each recorded signal names
    // its job and `shutdown`'s liveness poll sees both as already gone.
    const A: u32 = 4_100_001;
    const B: u32 = 4_100_002;
    let mut app = App::test_fixture_unpersisted();
    start_job_with_pid(&mut app, "a", A);
    start_job_with_pid(&mut app, "b", B);
    assert_eq!(app.jobs.pids(), vec![A, B], "two distinct jobs");
    app.jobs.set_signal(shell::signal_probe::record);
    shell::signal_probe::take();

    jobs_cmd::shutdown(&mut app).await;
    let during = shell::signal_probe::take();
    let term = shell::SIGTERM_NUM;
    let kill = shell::SIGKILL_NUM;
    let expected = if shell::TERM_IS_GRACEFUL {
        // `signal_all` TERMs each job, then `kill_all_now` TERM+KILLs each.
        vec![
            (A, term),
            (B, term),
            (A, term),
            (A, kill),
            (B, term),
            (B, kill),
        ]
    } else {
        // One forced TERM per job; no escalation, no second pass.
        vec![(A, term), (B, term)]
    };
    assert_eq!(during, expected, "shutdown's signals");

    drop(app);
    let after_drop = if shell::TERM_IS_GRACEFUL {
        // Unix: `Drop` stays armed and runs its own TERM+KILL pass.
        vec![(A, term), (A, kill), (B, term), (B, kill)]
    } else {
        vec![]
    };
    assert_eq!(
        shell::signal_probe::take(),
        after_drop,
        "Drop's signals after shutdown"
    );
}

/// The panic path skips `shutdown`, so nothing has disarmed the table and
/// `Drop` must still kill every job. A job started after `shutdown` re-arms it.
#[tokio::test]
async fn drop_still_kills_when_shutdown_never_ran_or_a_job_came_after() {
    let mut app = App::test_fixture_unpersisted();
    start_job(&mut app, "a");
    app.jobs.set_signal(shell::signal_probe::record);
    shell::signal_probe::take();
    drop(app);
    let per_job = if shell::TERM_IS_GRACEFUL { 2 } else { 1 };
    assert_eq!(shell::signal_probe::take().len(), per_job, "panic path");

    let mut app = App::test_fixture_unpersisted();
    start_job(&mut app, "a");
    app.jobs.set_signal(shell::signal_probe::record);
    jobs_cmd::shutdown(&mut app).await;
    start_job(&mut app, "late");
    shell::signal_probe::take();
    drop(app);
    assert_eq!(
        shell::signal_probe::take().len(),
        2 * per_job,
        "both the old job and the one started after teardown"
    );
}

/// A delivery that reports failure may leave a live group, so `shutdown`
/// must not disarm: `Drop` stays the retry (#2822). Two jobs on distinct
/// pids, one delivery failing — the first job's, the second's, or only a
/// KILL escalation — and the whole sequence is pinned: `shutdown` still
/// reaches every job, and `Drop` then retries every job with the right
/// signals. (Unix never disarms, so its `Drop` pass is the same either way.)
#[tokio::test]
async fn a_failed_signal_keeps_drop_armed_to_retry() {
    const A: u32 = 4_100_011;
    const B: u32 = 4_100_012;
    let (t, k) = (shell::SIGTERM_NUM, shell::SIGKILL_NUM);
    let mut failures = vec![(A, t), (B, t)];
    if shell::TERM_IS_GRACEFUL {
        failures.push((A, k));
    }
    for fail in failures {
        let mut app = App::test_fixture_unpersisted();
        start_job_with_pid(&mut app, "a", A);
        start_job_with_pid(&mut app, "b", B);
        app.jobs.set_signal(shell::signal_probe::record);
        shell::signal_probe::take();
        shell::signal_probe::fail_on(fail.0, fail.1);

        jobs_cmd::shutdown(&mut app).await;
        let during = if shell::TERM_IS_GRACEFUL {
            vec![(A, t), (B, t), (A, t), (A, k), (B, t), (B, k)]
        } else {
            vec![(A, t), (B, t)]
        };
        assert_eq!(shell::signal_probe::take(), during, "shutdown, {fail:?}");

        drop(app);
        let retry = if shell::TERM_IS_GRACEFUL {
            vec![(A, t), (A, k), (B, t), (B, k)]
        } else {
            vec![(A, t), (B, t)]
        };
        assert_eq!(shell::signal_probe::take(), retry, "Drop retried, {fail:?}");
        shell::signal_probe::clear_fails();
    }
}

/// How many times `shutdown` runs the forced kill on one job: only the
/// `signal_all` TERM, which is already `taskkill /F /T` (#2809).
#[cfg(windows)]
const KILLS_PER_JOB: u32 = 1;

/// About 29 s of a process that needs no stdin. `ping`, not `timeout`: the
/// latter refuses a null stdin. By full path, so the runner's PATH does not
/// decide whether the job starts.
#[cfg(windows)]
const WIN_LONG_CMD: &str = r"%SystemRoot%\System32\PING.EXE -n 30 127.0.0.1 >NUL";

/// Where TERM is already a forced tree kill, shutdown must not sit out the
/// grace polling a `pid_alive` that can only answer "alive". The job still
/// ends, and the spool directory goes even though the reader task has not
/// been polled since and so still holds its log open.
#[cfg(windows)]
#[tokio::test]
async fn shutdown_skips_the_grace_where_term_is_already_forced() {
    // `taskkill` is a process per call and a loaded runner stretches it, so
    // price the kills on a scratch tree first. Measured against the bare
    // grace, slow kills would read as a wait that never happened.
    let (mut scratch, scratch_pid) = shell::spawn(WIN_LONG_CMD, None).await.expect("scratch");
    let t0 = std::time::Instant::now();
    for _ in 0..KILLS_PER_JOB {
        shell::signal_group(scratch_pid, shell::SIGKILL_NUM);
    }
    let kills = t0.elapsed();
    let _ = scratch.wait().await;

    let (tx, mut rx) = mpsc::channel(256);
    let mut app = App::test_fixture_unpersisted();
    let cmd = format!("echo ready& {WIN_LONG_CMD}");
    jobs_cmd::launch(&mut app, &cmd, true, &tx).await;
    assert_eq!(app.jobs.pids().len(), 1, "one job started");
    await_ready(&mut rx).await;
    assert!(jobs_cmd::spool_dir(&app).exists());
    let t0 = std::time::Instant::now();
    jobs_cmd::shutdown(&mut app).await;
    let took = t0.elapsed();
    assert!(
        took < kills + shell::KILL_GRACE / 2,
        "waited out the grace: {took:?}, of which the kills cost about {kills:?}"
    );
    assert!(!jobs_cmd::spool_dir(&app).exists());
    // There is no liveness probe to ask here, so the job's end is read off
    // the stream, well inside the time `ping` had left to run.
    let wait = std::time::Duration::from_secs(5);
    loop {
        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Some(StreamMsg::ShellDone { .. })) => break,
            Ok(Some(_)) => {}
            other => panic!("job outlived shutdown ({other:?})"),
        }
    }
}

/// TERM goes first: a job that handles it gets to run its handler, and
/// shutdown does not sit out the whole grace waiting on it. (The spool is
/// gone by the time shutdown returns, so the handler's output is read from
/// the stream instead.)
#[cfg(unix)]
#[tokio::test]
async fn shutdown_sends_term_first() {
    let (tx, mut rx) = mpsc::channel(256);
    let mut app = App::test_fixture_unpersisted();
    let pid = launch_real(&mut app, "trap 'echo bye; exit 0' TERM", &tx, &mut rx).await;
    let t0 = std::time::Instant::now();
    jobs_cmd::shutdown(&mut app).await;
    assert!(t0.elapsed() < shell::KILL_GRACE, "waited out the grace");
    assert!(!shell::pid_alive(pid));
    // The reader may still be draining the pipe when shutdown returns.
    let mut out = String::new();
    let wait = std::time::Duration::from_secs(2);
    while !out.contains("bye") {
        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Some(StreamMsg::ShellOutput { chunk, .. })) => out.push_str(&chunk),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(out.contains("bye"), "TERM handler never ran: {out:?}");
}

#[test]
fn help_teaches_backgrounding() {
    let help = help_text();
    for needle in [
        "Ctrl+B",
        "!cmd &",
        "/jobs",
        "/jobs fg",
        "/bg",
        "/background",
        "/jobs kill",
    ] {
        assert!(help.contains(needle), "/help never mentions {needle}");
    }
    let keys = help.lines().find(|l| l.starts_with("keys")).unwrap();
    assert!(keys.contains("Ctrl+B"), "{keys}");
}
