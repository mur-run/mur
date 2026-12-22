//! Background `!cmd` jobs: launch, detach and finish glue (`jobs_cmd`).

use super::super::*;

mod commands;
mod detach;
mod shutdown;

/// Begin a foreground command on pid 0 and detach it; returns its generation.
fn start_job(app: &mut App, cmd: &str) -> u64 {
    start_job_with_pid(app, cmd, 0)
}

/// Like `start_job`, but the job carries `pid`, so a recorded signal says
/// which job it went to. Only ever probed (`kill(pid, 0)`) or recorded by the
/// signal hook, never delivered, so pick one that is not a live process.
fn start_job_with_pid(app: &mut App, cmd: &str, pid: u32) -> u64 {
    let (c_tx, _c_rx) = tokio::sync::oneshot::channel();
    let gen_id = app
        .shell
        .begin(shell::OwnedPid::unowned(pid), c_tx)
        .expect("slot");
    app.begin_shell(cmd);
    jobs_cmd::detach_foreground(app).expect("detached");
    gen_id
}

fn ctrl(c: char) -> Event {
    Event::Key(crossterm::event::KeyEvent {
        code: KeyCode::Char(c),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: crossterm::event::KeyEventState::NONE,
    })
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
                pid: shell::OwnedPid::unowned(0),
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
    // Short foreground sleeps, not `sleep 30 & wait`: with the latter, a TERM
    // sent right after `ready` sometimes left bash 3.2 (macOS) in `wait` with
    // its trap not run, so the job sat out the whole grace (#3044). A trap
    // that is pending here runs once the current sleep returns.
    // POSIX only promises whole seconds, so fractional `sleep` is probed first
    // (before `ready`); otherwise the loop would spin and end early. The loop
    // is bounded at about 30 s either way.
    jobs_cmd::launch(
        app,
        &format!(
            "n=0.05; max=600; sleep $n 2>/dev/null || {{ n=1; max=30; }}; {cmd}; echo ready; \
             i=0; while [ $i -lt $max ]; do sleep $n; i=$((i+1)); done"
        ),
        true,
        tx,
    )
    .await;
    let pids = app.jobs.pids();
    assert_eq!(pids.len(), 1, "one job started");
    await_ready(rx).await;
    pids[0]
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
