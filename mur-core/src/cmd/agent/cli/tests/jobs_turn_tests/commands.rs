//! `/jobs`, `/fg`, `/kill` and the commands that leave jobs running.

use super::*;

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
    app.shell.begin(shell::OwnedPid::unowned(0), c).unwrap();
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
    app.shell.begin(shell::OwnedPid::unowned(0), c).unwrap();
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
