//! `mur fleet pause <name>` (pause/resume design §4).
//!
//! The command writes the `.paused` sentinel naming the live run, then waits
//! for the run to answer: either its process exits having written a
//! checkpoint (success), or it says it cannot be paused (refusal, sentinel
//! removed, the run keeps going). It never returns success without a
//! checkpoint on disk.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::loop_run::{checkpoint, run_lock};
use super::{control, progress, store};

/// How `pause` treats the member turns in flight (#2492).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PauseMode {
    /// Let every turn in flight finish, then halt: nothing is discarded and
    /// nothing is repeated on resume. Takes as long as the slowest turn.
    /// Only a run executing this version or later honors it: an older
    /// executor reads any pause as a cancelling one (see the fleets guide).
    #[default]
    Graceful,
    /// Cancel the turns in flight with `tasks/cancel` and halt at once. They
    /// re-run from their start on resume; what they already did is not rolled
    /// back and may be done again.
    Now,
}

impl PauseMode {
    /// The mode a `--now` flag selects; the one conversion every surface
    /// (CLI, `/deep-research`, Hub IPC) shares.
    pub fn from_now(now: bool) -> Self {
        if now {
            PauseMode::Now
        } else {
            PauseMode::Graceful
        }
    }

    /// How long `pause` waits for the run to reach a safe point. `Now` only
    /// has to cover the cancel (the DAG polls the halt signal every second)
    /// plus the checkpoint write. `Graceful` waits out a member turn, which
    /// can run for many minutes (one took 877 s), so it gets a long bound; a
    /// timeout leaves the pause requested and says so.
    pub(crate) fn wait(self) -> Duration {
        match self {
            PauseMode::Now => PAUSE_NOW_WAIT,
            PauseMode::Graceful => PAUSE_GRACEFUL_WAIT,
        }
    }
}

/// How long `pause --now` waits for the run to reach its safe point: turns
/// are cancelled, so only the cancel round-trip and checkpoint remain.
const PAUSE_NOW_WAIT: Duration = Duration::from_secs(120);
/// How long a graceful `pause` waits: the slowest in-flight member turn must
/// finish first, so the bound is a long turn, not a cancel round-trip.
const PAUSE_GRACEFUL_WAIT: Duration = Duration::from_secs(30 * 60);

const PAUSE_POLL: Duration = Duration::from_millis(250);

/// What `pause` found, decided before anything is written.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// A live run to target.
    Pause {
        run_id: String,
    },
    /// Already paused with a checkpoint: nothing to do.
    AlreadyPaused,
    Refuse(String),
}

fn verdict(mur_home: &Path, name: &str) -> Verdict {
    if control::is_stopped(mur_home, name) {
        return Verdict::Refuse(format!("fleet '{name}' is stopped; stop wins over pause"));
    }
    let progress = progress::load(mur_home, name).map(|(p, _)| p);
    let held = run_lock::is_held(mur_home, name);
    if let Some(run_id) = control::paused_run_id(mur_home, name) {
        // The run named by the sentinel has exited with a checkpoint: paused.
        if !held
            && checkpoint::load(mur_home, name, &run_id)
                .ok()
                .flatten()
                .is_some()
        {
            return Verdict::AlreadyPaused;
        }
    }
    if !held {
        return Verdict::Refuse(format!("fleet '{name}' has no running run to pause"));
    }
    // A one-shot run holds the same lock (#2531) but writes no progress and
    // reads no pause marker. Whatever progress is on disk is a crashed loop's,
    // so it must not name the run to pause (#2554).
    if run_lock::is_held_by_one_shot(mur_home, name) {
        return Verdict::Refuse(format!(
            "fleet '{name}' is on a one-shot run, which cannot be paused; only a `--loop` run can"
        ));
    }
    let Some(p) = progress else {
        return Verdict::Refuse(format!("fleet '{name}' has no running run to pause"));
    };
    if p.finished_at.is_some() || p.paused_at.is_some() {
        return Verdict::Refuse(format!("fleet '{name}' has no running run to pause"));
    }
    Verdict::Pause { run_id: p.run_id }
}

/// Would `mur fleet pause <name>` act right now? The same verdict the command
/// uses, so a surface offering Pause cannot disagree with the CLI. It reads the
/// run lock, not the job queue: a goal-mode loop (Hub Run, deep-research)
/// holds the lock without ever creating a job record.
#[allow(dead_code)] // consumed by mur-hub-gui (workspace-excluded Pause button)
pub fn pausable(mur_home: &Path, name: &str) -> bool {
    matches!(verdict(mur_home, name), Verdict::Pause { .. })
}

/// Where a fleet stands with respect to pause, for surfaces that render it
/// (the Hub's buttons and status pill). One derivation, so the Hub and
/// `mur fleet list` cannot disagree about when a pause has landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PausePhase {
    /// No pause in play.
    None,
    /// `.paused` names a live run that has not reached a safe point yet
    /// (design §5.5: still `Running`, `list` keeps showing `▶`).
    Pausing,
    /// `.paused` names a run whose record reads `Paused`: resumable.
    Paused,
}

/// [`PausePhase`] of `name`. A stopped fleet is never `Pausing` (stop wins),
/// and a sentinel whose run is gone without reaching `Paused` reads `None` —
/// nothing is on its way to a safe point.
pub fn phase(mur_home: &Path, name: &str) -> PausePhase {
    let Some(run_id) = control::paused_run_id(mur_home, name) else {
        return PausePhase::None;
    };
    let state = crate::run_status::store::load_in_fleet(mur_home, name, &run_id)
        .ok()
        .flatten()
        .map(|r| r.state);
    if state == Some(crate::run_status::State::Paused) {
        PausePhase::Paused
    } else if !control::is_stopped(mur_home, name) && run_lock::is_held(mur_home, name) {
        PausePhase::Pausing
    } else {
        PausePhase::None
    }
}

/// `mur fleet pause <name>`.
pub fn cmd_fleet_pause(mur_home: &Path, name: &str, mode: PauseMode) -> Result<()> {
    let done = pause_fleet(mur_home, name, mode, &mut |line| println!("{line}"))?;
    println!("{done}");
    Ok(())
}

/// Pause `name` and wait for the safe point, without writing to stdout.
/// `progress` receives the interim "pausing…" line; the returned string is
/// the final operator message. For callers that own the terminal (murmur's
/// TUI), where a `println!` would tear the screen. Blocks for up to
/// [`PauseMode::wait`], so async callers must run it on a blocking thread.
pub fn pause_fleet(
    mur_home: &Path,
    name: &str,
    mode: PauseMode,
    progress: &mut dyn FnMut(&str),
) -> Result<String> {
    let _ = store::load_fleet(mur_home, name)?;
    match verdict(mur_home, name) {
        Verdict::Refuse(msg) => bail!("{msg}"),
        Verdict::AlreadyPaused => Ok(format!(
            "Fleet '{name}' is already paused. Continue it with `mur fleet resume {name}`."
        )),
        Verdict::Pause { run_id } => request_pause(mur_home, name, &run_id, mode, progress),
    }
}

/// How a finished temp file is moved over the sentinel. A seam so tests can
/// force an overlap, a contended replace, or a failure deterministically.
type Persist<'a> =
    dyn FnMut(tempfile::NamedTempFile, &Path) -> Result<(), tempfile::PersistError> + 'a;

/// Atomically write the pause sentinel naming `run_id`, returning the request
/// it recorded. Each writer gets its own uniquely named temp file in the fleet
/// dir, so two concurrent `pause` calls cannot interleave their bytes or race
/// each other's rename (#2828).
pub(crate) fn write_pause_sentinel(
    mur_home: &Path,
    name: &str,
    run_id: &str,
    mode: PauseMode,
) -> Result<control::PauseRequest> {
    write_pause_sentinel_with(mur_home, name, run_id, mode, &mut |tmp, target| {
        tmp.persist(target).map(|_| ())
    })
}

fn write_pause_sentinel_with(
    mur_home: &Path,
    name: &str,
    run_id: &str,
    mode: PauseMode,
    persist: &mut Persist<'_>,
) -> Result<control::PauseRequest> {
    let (tmp, request) = stage_pause_sentinel(mur_home, name, run_id, mode)?;
    commit_pause_sentinel(mur_home, name, tmp, request, persist)
}

/// Build the sentinel body in this writer's own temp file in the fleet dir,
/// under a fresh `request_id` that names this one `pause` call. Unlocked:
/// writers stage in parallel, and nothing reads a temp file.
fn stage_pause_sentinel(
    mur_home: &Path,
    name: &str,
    run_id: &str,
    mode: PauseMode,
) -> Result<(tempfile::NamedTempFile, control::PauseRequest)> {
    let sentinel = control::paused_path(mur_home, name);
    let dir = sentinel
        .parent()
        .ok_or_else(|| anyhow::anyhow!("pause sentinel has no parent dir"))?;
    let request_id = uuid::Uuid::new_v4().to_string();
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    let request = control::PauseRequest {
        run_id: run_id.to_string(),
        request_id: Some(request_id),
        now: mode == PauseMode::Now,
    };
    write_sentinel_body(&mut tmp, &request)?;
    Ok((tmp, request))
}

/// Write `request` as the sentinel body into `tmp`, replacing whatever it held.
fn write_sentinel_body(
    tmp: &mut tempfile::NamedTempFile,
    request: &control::PauseRequest,
) -> std::io::Result<()> {
    use std::io::Seek;
    let file = tmp.as_file_mut();
    file.set_len(0)?;
    file.rewind()?;
    write!(
        file,
        "run_id: {}\nrequest_id: {}\nrequested_at: {}\n",
        request.run_id,
        request.request_id.as_deref().unwrap_or_default(),
        chrono::Utc::now().to_rfc3339()
    )?;
    if request.now {
        writeln!(file, "mode: {}", control::PAUSE_NOW_MODE)?;
    }
    file.sync_all()
}

/// Move a staged temp file over the sentinel under
/// [`control::sentinel_lock`], which orders it against every check-then-remove
/// of the sentinel. Returns the request the sentinel now holds.
///
/// The mode that takes effect is decided here, under the lock: a graceful
/// request for a run whose sentinel already asks `--now` keeps `--now`. A
/// `--now` request only stays pending until the executor polls it, so a plain
/// `pause` landing in that window must not quietly turn it back into a wait
/// (#2948 review). Only resume, stop or cleanup — which remove the sentinel —
/// end it.
fn commit_pause_sentinel(
    mur_home: &Path,
    name: &str,
    mut tmp: tempfile::NamedTempFile,
    mut request: control::PauseRequest,
    persist: &mut Persist<'_>,
) -> Result<control::PauseRequest> {
    let sentinel = control::paused_path(mur_home, name);
    let _lock = control::sentinel_lock(mur_home, name)?;
    if !request.now
        && control::pause_request(mur_home, name)
            .is_some_and(|held| held.run_id == request.run_id && held.now)
    {
        request.now = true;
        write_sentinel_body(&mut tmp, &request)?;
    }
    persist_with_retry(tmp, &sentinel, cfg!(windows), PERSIST_RETRY_BUDGET, persist)?;
    Ok(request)
}

/// Wall-clock budget for retrying a contended sentinel replace on Windows.
/// A deadline, not a count, so coarse sleep granularity cannot stretch it. It
/// gates whether another attempt starts, not the total: the attempt begun just
/// before the deadline still runs, so the call can outlast it by one replace.
const PERSIST_RETRY_BUDGET: Duration = Duration::from_secs(2);
/// Pause between those retries.
const PERSIST_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Move `tmp` over `target`. On Windows, `MoveFileEx` fails with
/// `ERROR_ACCESS_DENIED` while another writer's replace of the same target is
/// still in flight (the old file is delete-pending), so with `retry_denied`
/// a `PermissionDenied` is retried until `budget` is spent. Elsewhere the
/// first error is final, because `rename` replaces atomically and does not
/// contend. On any error the temp file is dropped, which deletes it.
fn persist_with_retry(
    mut tmp: tempfile::NamedTempFile,
    target: &Path,
    retry_denied: bool,
    budget: Duration,
    persist: &mut Persist<'_>,
) -> std::io::Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        match persist(tmp, target) {
            Ok(()) => return Ok(()),
            Err(e)
                if retry_denied
                    && e.error.kind() == std::io::ErrorKind::PermissionDenied
                    && Instant::now() < deadline =>
            {
                tmp = e.file;
                std::thread::sleep(
                    PERSIST_RETRY_DELAY.min(deadline.saturating_duration_since(Instant::now())),
                );
                // The sleep can reach the deadline; no attempt starts past it.
                if Instant::now() >= deadline {
                    return Err(e.error);
                }
            }
            Err(e) => return Err(e.error),
        }
    }
}

fn request_pause(
    mur_home: &Path,
    name: &str,
    run_id: &str,
    mode: PauseMode,
    progress: &mut dyn FnMut(&str),
) -> Result<String> {
    checkpoint::clear_pause_refusal(mur_home, name, run_id);
    let request = write_pause_sentinel(mur_home, name, run_id, mode)?;
    // A pending `--now` for this run wins over a graceful ask (see
    // `commit_pause_sentinel`); report and wait on what actually took effect.
    let mode = if request.now { PauseMode::Now } else { mode };
    progress(&match mode {
        PauseMode::Now => format!(
            "Pausing fleet '{name}' (run {run_id}) now: member turns in flight are cancelled and re-run on resume…"
        ),
        PauseMode::Graceful => format!(
            "Pausing fleet '{name}' (run {run_id}): waiting for member turns in flight to finish; `--now` cancels them instead…"
        ),
    });

    let wait = mode.wait();
    let deadline = Instant::now() + wait;
    loop {
        match poll(mur_home, name, run_id, &mut || {
            run_lock::is_held(mur_home, name)
        }) {
            Poll::Paused => {
                return Ok(format!(
                    "Fleet '{name}' paused. Continue with `mur fleet resume {name}`, or discard with `mur fleet stop {name}`."
                ));
            }
            Poll::Refused(why) => {
                control::remove_pause_if_unchanged(mur_home, name, &request);
                bail!("fleet '{name}' cannot be paused, the run keeps going: {why}");
            }
            Poll::Stopped => {
                control::remove_pause_if_unchanged(mur_home, name, &request);
                bail!("fleet '{name}' was stopped while pausing; stop wins over pause");
            }
            Poll::Finished => {
                // The run ended without a checkpoint (it finished first, or died).
                control::remove_pause_if_unchanged(mur_home, name, &request);
                bail!(
                    "fleet '{name}': the run finished before the pause took effect — nothing to resume"
                );
            }
            Poll::Waiting => {}
        }
        if Instant::now() >= deadline {
            // Leave the sentinel: the run may still reach a safe point, and
            // a second `pause` is idempotent. Say what is true.
            bail!(
                "fleet '{name}': the run has not reached a safe point after {}s; the pause is still requested — check `mur fleet status {name}`",
                wait.as_secs()
            );
        }
        std::thread::sleep(PAUSE_POLL);
    }
}

/// What one look at the run found while `pause` waits.
#[derive(Debug, PartialEq, Eq)]
enum Poll {
    Paused,
    Refused(String),
    Stopped,
    Finished,
    Waiting,
}

/// One poll of the pausing run. `is_held` is the run-lock probe, injected so a
/// test can release the lock at an exact point.
fn poll(mur_home: &Path, name: &str, run_id: &str, is_held: &mut dyn FnMut() -> bool) -> Poll {
    // The checkpoint exists only once the loop wrote it, and the run
    // lock is released only once the process has exited: both together
    // mean the run is halted and resumable.
    if !is_held()
        && checkpoint::load(mur_home, name, run_id)
            .ok()
            .flatten()
            .is_some()
    {
        return Poll::Paused;
    }
    if let Some(why) = checkpoint::pause_refusal(mur_home, name, run_id) {
        return Poll::Refused(why);
    }
    if control::is_stopped(mur_home, name) {
        return Poll::Stopped;
    }
    if !is_held() {
        // Re-read before concluding (design §8.5): the loop may have
        // checkpointed and released the lock between the first look and
        // this one. That run paused; it did not finish.
        if checkpoint::load(mur_home, name, run_id)
            .ok()
            .flatten()
            .is_some()
        {
            return Poll::Paused;
        }
        return Poll::Finished;
    }
    Poll::Waiting
}

#[cfg(test)]
#[path = "pause_tests.rs"]
mod tests;
