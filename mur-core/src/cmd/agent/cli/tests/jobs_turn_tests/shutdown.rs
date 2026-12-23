//! Shutdown and Drop: TERM then KILL, spool cleanup, one signal per job.

use super::*;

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
    // Otherwise the job ended by itself and KILL was never needed.
    assert!(
        t0.elapsed() >= shell::KILL_GRACE,
        "job ended before the grace ran out"
    );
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
    let scratch = shell::spawn(WIN_LONG_CMD, None).await.expect("scratch");
    let scratch_pid = scratch.claim();
    let t0 = std::time::Instant::now();
    for _ in 0..KILLS_PER_JOB {
        shell::signal_group(scratch_pid, shell::SIGKILL_NUM);
    }
    let kills = t0.elapsed();
    // `wait` also releases the claim.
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
