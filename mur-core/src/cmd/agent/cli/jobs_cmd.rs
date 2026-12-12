//! Glue between the `!cmd` launcher, the foreground slot and the job table:
//! start a command (foreground or `&`), move the running one to the
//! background, and settle a job that finished.
//!
//! The spawned task is the same in every case — `run` then `ShellDone`. It
//! never knows whether it is a job; only who listens to its generation does.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use super::app::App;
use super::persist;
use super::shell::{self, Home, JobOrigin, JobRoute};
use super::slash_cmds;
use super::stream::StreamMsg;
use super::turn::{finish_shell_turn, steer_now};

/// This murmur's spool directory: one per process, swept when it is gone.
/// How long a "quit kills N jobs" warning stays armed for the confirming press.
pub const QUIT_JOBS_WINDOW: Duration = Duration::from_secs(3);

/// Gate a quit while background jobs run: the first press warns and arms,
/// a second within `QUIT_JOBS_WINDOW` goes through. `true` = hold the quit.
/// It never kills anything itself; the teardown after the loop does.
pub(super) fn quit_needs_confirm(app: &mut App) -> bool {
    let n = app.jobs.len();
    // #2712: a background turn whose reply only this murmur can save.
    let held = app.bg_turns.held_here();
    if n == 0 && held == 0 {
        return false;
    }
    if app
        .jobs_quit_armed_at
        .is_some_and(|t| t.elapsed() < QUIT_JOBS_WINDOW)
    {
        app.jobs_quit_armed_at = None;
        return false;
    }
    app.jobs_quit_armed_at = Some(Instant::now());
    let mut what = Vec::new();
    if n > 0 {
        let (s, them) = if n == 1 { ("", "it") } else { ("s", "them") };
        what.push(format!("{n} job{s} running — quit kills {them}"));
    }
    if held > 0 {
        let (s, its) = if held == 1 {
            ("", "its")
        } else {
            ("s", "their")
        };
        what.push(format!(
            "{held} background turn{s} — quit loses {its} reply"
        ));
    }
    app.push_system(format!("{}; quit again to confirm", what.join("; ")));
    true
}

pub(super) fn spool_dir(app: &App) -> PathBuf {
    shell::session_dir(&app.home, std::process::id())
}

/// Quit's teardown: give every job's group SIGTERM, wait up to `KILL_GRACE`
/// for them to go and KILL whatever is left, then remove this session's
/// spools. Where TERM is already a forced tree kill (Windows) there is
/// nothing left to wait on or escalate, so the TERM is the whole teardown.
///
/// Runs before the terminal is restored, so a job printing from its TERM
/// handler cannot scribble over the shell prompt. `Drop for Jobs` stays the
/// backstop for a panic, where nothing is left to wait on a grace.
pub(super) async fn shutdown(app: &mut App) {
    if !app.jobs.is_empty() {
        let mut all_ok = app.jobs.signal_all(shell::SIGTERM_NUM);
        // Where TERM is already a forced kill (Windows), waiting out the
        // grace only delays quit (`pid_alive` cannot report the exit there)
        // and a KILL would re-run a synchronous `taskkill` on a dead tree.
        if shell::TERM_IS_GRACEFUL {
            // pid 0 is a state-machine stand-in, never a process: `kill(0, 0)`
            // probes our own group and would always answer "alive".
            let pids: Vec<u32> = app.jobs.pids().into_iter().filter(|&p| p != 0).collect();
            let deadline = Instant::now() + shell::KILL_GRACE;
            while Instant::now() < deadline && pids.iter().any(|&p| shell::pid_alive(p)) {
                tokio::time::sleep(SHUTDOWN_POLL).await;
            }
            all_ok &= app.jobs.kill_all_now();
            // Unix keeps `Drop for Jobs` armed, unchanged by #2809: its
            // TERM+KILL pass after this is a cheap `killpg` backstop.
        }
        // Windows: TERM was already a forced `taskkill /F /T`, so `Drop` would
        // only spawn another synchronous `taskkill` against a dead tree. Disarm
        // only when every delivery succeeded (#2822); after a failure `Drop`
        // stays armed and retries, as it does for a panic.
        if !shell::TERM_IS_GRACEFUL && all_ok {
            app.jobs.disarm();
        }
    }
    match std::fs::remove_dir_all(spool_dir(app)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::debug!(error = %e, "could not remove murmur job spools"),
    }
}

/// How often `shutdown` re-checks whether the jobs honoured SIGTERM.
const SHUTDOWN_POLL: Duration = Duration::from_millis(super::SPINNER_MS);

/// Where a job started right now belongs.
pub(super) fn origin_now(app: &App) -> JobOrigin {
    JobOrigin {
        epoch: app.session_epoch,
        channel_id: app.channel.as_ref().map(|c| c.id.clone()),
        tag: app
            .channel
            .as_ref()
            .map(|c| slash_cmds::handle_of(c.ordinal, &c.handle))
            .unwrap_or_else(|| shell::UNSAVED_TAG.into()),
    }
}

/// Spawn `cmd`. `background` makes it a job from the start; otherwise it
/// takes the foreground slot exactly as a plain `!cmd` always has.
pub(super) async fn launch(
    app: &mut App,
    cmd: &str,
    background: bool,
    tx: &mpsc::Sender<StreamMsg>,
) {
    // Refuse before spawning: a process with nowhere to live would have to
    // be killed again.
    if background && app.jobs.len() >= shell::MAX_JOBS {
        app.push_system(shell::jobs_full_note());
        return;
    }
    let (child, pid) = match shell::spawn(cmd, app.shell_term_size()).await {
        Ok(v) => v,
        Err(e) => {
            // Nothing to cancel and nothing to stream: one finished card.
            app.begin_shell(cmd);
            let end = shell::ShellEnd::SpawnFailed(e.to_string());
            let output = app.finish_shell(&end);
            finish_shell_turn(app, cmd, &end, output, tx);
            return;
        }
    };
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let (gen_id, spool) = if background {
        let gen_id = app.shell.alloc_gen();
        let d = shell::Detached {
            gen_id,
            pid,
            cancel: cancel_tx,
        };
        let spool = open_spool(app, gen_id, true);
        let path = spool.as_ref().map(|s| s.path().to_path_buf());
        let origin = origin_now(app);
        match app.jobs.insert(
            d,
            cmd.to_string(),
            Instant::now(),
            String::new(),
            origin,
            path,
        ) {
            // Name the command: its `$ cmd` card only lands when it finishes,
            // so without it this line reads as coming before its command.
            Ok(id) => app.push_system(format!(
                "[{id}] $ {cmd} — started in the background — /jobs to list, /jobs kill {id} to stop"
            )),
            Err(_) => {
                // Unreachable given the cap check above; refuse rather than leak.
                shell::signal_group(pid, shell::SIGKILL_NUM);
                return;
            }
        }
        (gen_id, spool)
    } else {
        let Some(gen_id) = app.shell.begin(pid, cancel_tx) else {
            // Unreachable given the caller's busy check; refuse rather than leak.
            shell::signal_group(pid, shell::SIGKILL_NUM);
            return;
        };
        // D2: the live region exists from the keypress, so `!sleep 45` is
        // visibly running rather than silent for 45 seconds.
        app.begin_shell(cmd);
        (gen_id, open_spool(app, gen_id, false))
    };
    let (cmd, t) = (cmd.to_string(), tx.clone());
    tokio::spawn(async move {
        let end = shell::run(child, pid, gen_id, t.clone(), cancel_rx, spool).await;
        let _ = t.send(StreamMsg::ShellDone { gen_id, cmd, end }).await;
    });
}

/// The spool for `gen_id`, or `None`: a command without one still runs, it
/// just has no full log for `/jobs N`. Foreground commands write one too so
/// Ctrl+B can hand over the whole log; [`discard_spool`] removes it once the
/// command finishes in the foreground. Only a job (`background`) is told when
/// its spool can't be created — a plain `!cmd` user never sees job wording.
fn open_spool(app: &mut App, gen_id: u64, background: bool) -> Option<shell::Spool> {
    match shell::Spool::create(&spool_dir(app), gen_id) {
        Ok(s) => Some(s),
        Err(e) if background => {
            app.push_system(format!("job output is not being saved to disk: {e}"));
            None
        }
        Err(e) => {
            tracing::debug!(gen_id, "foreground spool not created: {e}");
            None
        }
    }
}

/// Remove the spool of a `!cmd` that finished in the foreground. Its writer
/// was dropped when `run` returned, so the file is closed; a missing file is
/// fine (creation may have failed).
pub(super) fn discard_spool(app: &App, gen_id: u64) {
    let _ = std::fs::remove_file(shell::spool_path(&spool_dir(app), gen_id));
}

/// Move the foreground `!cmd` into the job table without touching the
/// process. `Ok(job id)`, or `Err(note)` with the foreground unchanged.
pub(super) fn detach_foreground(app: &mut App) -> Result<u64, String> {
    let Some(live) = app.live_shell.as_ref() else {
        return Err("no !command is running in the foreground".into());
    };
    if !live.detachable {
        return Err("this command can't be backgrounded".into());
    }
    if app.jobs.len() >= shell::MAX_JOBS {
        return Err(shell::jobs_full_note());
    }
    // `None` for a command already being cancelled: it is on its way out.
    let Some(d) = app.shell.detach() else {
        return Err("no !command is running in the foreground".into());
    };
    let gen_id = d.gen_id;
    let live = app.live_shell.take().expect("checked above");
    let spool = shell::spool_path(&spool_dir(app), gen_id);
    let spool = spool.exists().then_some(spool);
    let tail = shell::cap_tail(&live.text, shell::JOB_TAIL_BYTES);
    let origin = origin_now(app);
    match app
        .jobs
        .insert(d, live.cmd.clone(), live.started, tail, origin, spool)
    {
        Ok(id) => {
            app.push_system(format!("[{id}] moved to the background"));
            Ok(id)
        }
        Err(d) => {
            // Unreachable given the cap check; put everything back as it was.
            let _ = app.shell.adopt(d);
            app.live_shell = Some(live);
            Err(shell::jobs_full_note())
        }
    }
}

/// Settle a finished job: write its card where it belongs, then hand its
/// output to the agent — steer, queue, or skip. Never opens a turn.
pub(super) fn finish_job(
    app: &mut App,
    job: shell::Job,
    end: &shell::ShellEnd,
    tx: &mpsc::Sender<StreamMsg>,
) {
    let mut body = job.tail.clone();
    if let Some(t) = end.card_tail() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&t);
    }
    let body = body.trim_end().to_string();
    let card = if body.is_empty() {
        format!("$ {}", job.cmd)
    } else {
        format!("$ {}\n{body}", job.cmd)
    };
    let cur_channel = app.channel.as_ref().map(|c| c.id.clone());
    let home = shell::resolve_home(&job.origin, app.session_epoch, cur_channel.as_deref());
    match &home {
        Home::Current => {
            let _ = app.push_job_card(&card);
        }
        Home::Other(channel_id) => {
            let written = persist::Session::open_existing(&app.home, &app.agent, channel_id)
                .and_then(|mut s| s.append("shell", &card, None, &[]));
            let status = end
                .card_tail()
                .map(|t| t.trim_matches(['[', ']']).to_string())
                .unwrap_or_else(|| "exit 0".into());
            match written {
                Ok(_) => app.push_system(format!(
                    "[{}] {} finished ({status}) — card written to {}",
                    job.id, job.cmd, job.origin.tag
                )),
                Err(e) => app.push_system(format!(
                    "[{}] {} finished ({status}) — could not write its card to {}: {e:#}",
                    job.id, job.cmd, job.origin.tag
                )),
            }
        }
        // Its conversation was never saved: show it here, persist nothing.
        // The route below says why it goes no further.
        Home::Lost => app.show_job_card(&card),
    }
    let block = shell::shell_block(&job.cmd, &shell::cap_tail(&body, shell::SHELL_MAX_BYTES));
    match shell::route_job_output(
        end.reaches_agent(),
        &home,
        app.streaming,
        app.current_task_id.as_deref(),
    ) {
        JobRoute::Steer(task_id) => {
            let label = format!("$ {} output", job.cmd);
            steer_now(app, task_id, block, &label, tx);
        }
        JobRoute::Queue => app.jobs.enqueue(job.origin.clone(), block),
        JobRoute::Skip(why) => app.push_system(why),
    }
    // The spool file stays: `/jobs N` reads it until murmur exits.
}

/// `/jobs`: one row per running job, then one per background turn
/// (`bg_turn::list_lines`), then a pointer to finished jobs.
pub(super) fn list_text(app: &App, now: Instant) -> String {
    list_text_with(app, &[], now)
}

/// [`list_text`] with the background-turn rows already built.
pub(super) fn list_text_with(app: &App, turns: &[String], now: Instant) -> String {
    let mut lines: Vec<String> = app
        .jobs
        .iter()
        .map(|j| {
            let (head, elapsed) = row_parts(app, j, now);
            format!("{head} {} {elapsed}", j.cmd)
        })
        .collect();
    lines.extend(turns.iter().cloned());
    if lines.is_empty() {
        lines.push("no background jobs".into());
    }
    let done = app.jobs.finished().len();
    if done > 0 {
        lines.push(format!("{done} finished — /jobs N to view"));
    }
    lines.join("\n")
}

/// The parts of a job's row around its command: `[id] #tag state` and the
/// elapsed time. Shared by `/jobs` and the jobs row so the two read the same.
pub(super) fn row_parts(app: &App, j: &shell::Job, now: Instant) -> (String, String) {
    let state = if j.cancel.is_some() {
        super::app::SPINNER[app.spinner % super::app::SPINNER.len()]
    } else {
        JOB_STOPPING
    };
    let ms = now.saturating_duration_since(j.started).as_millis();
    let elapsed = super::call_summary::fmt_duration(u64::try_from(ms).unwrap_or(u64::MAX));
    (format!("[{}] #{} {state}", j.id, j.origin.tag), elapsed)
}

/// Shown in place of the spinner once `/jobs kill` fired and before `ShellDone`.
pub(super) const JOB_STOPPING: &str = "stopping";

fn no_job(id: u64) -> String {
    format!("no job {id} — /jobs to list")
}

/// `/jobs N`: the tail of job N's spool in the full-screen viewer. A
/// finished job's spool stays readable until murmur exits.
pub(super) fn open_view(app: &mut App, id: u64) -> Result<(), String> {
    let (cmd, spool) = app.jobs.spool_of(id).ok_or_else(|| no_job(id))?;
    let cmd = cmd.to_string();
    let (text, where_) = match spool {
        Some(path) => {
            let text = shell::read_tail(path, shell::JOB_VIEW_MAX_BYTES)
                .map_err(|e| format!("job {id}'s output can't be read: {e}"))?;
            (text, path.display().to_string())
        }
        // Only a running job can lack a spool (it could not be created):
        // its in-memory tail is all there is.
        None => {
            let tail = app.jobs.get(id).map(|j| j.tail.clone()).unwrap_or_default();
            (tail, "not saved to disk".to_string())
        }
    };
    let text = if text.is_empty() {
        "(no output yet)".to_string()
    } else {
        text
    };
    super::open_overlay(app, text, Some(format!("[{id}] {cmd} · {where_}")));
    Ok(())
}

fn job_or_latest(app: &App, id: Option<u64>) -> Result<u64, String> {
    match id {
        Some(id) => Ok(id),
        None => app
            .jobs
            .latest_id()
            .ok_or_else(|| "no background jobs".to_string()),
    }
}

/// `/jobs fg [N]`: make job N the foreground `!cmd` again. From here its finish
/// takes the foreground path, in whichever conversation is open now.
pub(super) fn foreground(app: &mut App, id: Option<u64>) -> Result<u64, String> {
    if app.live_shell.is_some() || !app.shell.is_idle() {
        return Err("a !command is already running in the foreground — Ctrl+B it first".into());
    }
    let id = job_or_latest(app, id)?;
    let mut job = app.jobs.take(id).ok_or_else(|| no_job(id))?;
    let Some(cancel) = job.cancel.take() else {
        app.jobs.put_back(job);
        return Err(format!("job {id} is stopping"));
    };
    let d = shell::Detached {
        gen_id: job.gen_id,
        pid: job.pid,
        cancel,
    };
    if let Err(d) = app.shell.adopt(d) {
        // Unreachable given the idle check; put the job back untouched.
        job.cancel = Some(d.cancel);
        app.jobs.put_back(job);
        return Err("a !command is already running in the foreground — Ctrl+B it first".into());
    }
    app.live_shell = Some(super::app::LiveShell {
        cmd: job.cmd,
        text: shell::cap_tail(&job.tail, shell::SHELL_CARD_MAX_BYTES),
        started: job.started,
        detachable: true,
    });
    app.scroll_back = 0;
    Ok(id)
}

/// `/jobs kill [N]`: fire job N's cancel. The row reads `stopping` until its
/// `ShellDone` arrives and `finish_job` writes the card.
pub(super) fn kill(app: &mut App, id: Option<u64>) -> Result<u64, String> {
    let id = job_or_latest(app, id)?;
    match app.jobs.request_kill(id) {
        Ok(()) => {
            app.push_system(format!("[{id}] stopping…"));
            Ok(id)
        }
        Err("already stopping") => Err(format!("job {id} is already stopping")),
        Err(_) => Err(no_job(id)),
    }
}

/// What a bare `/fg` or `/kill` answers: the `/jobs` form, never the action.
pub(super) fn moved_note(verb: &str, id: Option<u64>) -> String {
    let n = id.map(|n| format!(" {n}")).unwrap_or_default();
    format!("/{verb} is /jobs {verb} now → /jobs {verb}{n}")
}

/// The job commands, so `slash_cmds` keeps a single arm.
pub(super) fn dispatch(app: &mut App, cmd: super::app::SlashCmd) {
    use super::app::SlashCmd;
    let result = match cmd {
        SlashCmd::Jobs(None) => {
            let text = list_text(app, Instant::now());
            app.push_system(text);
            Ok(())
        }
        SlashCmd::Jobs(Some(id)) => open_view(app, id),
        SlashCmd::Fg(id) => foreground(app, id).map(|_| ()),
        SlashCmd::Bg => detach_foreground(app).map(|_| ()),
        SlashCmd::Kill(id) => kill(app, id).map(|_| ()),
        SlashCmd::JobsMoved { verb, id } => Err(moved_note(&verb, id)),
        _ => Ok(()),
    };
    if let Err(note) = result {
        app.push_system(note);
    }
}
