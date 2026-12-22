//! Phase 3 kill-switch. A `~/.mur/fleets/<name>/.stopped` sentinel disables a
//! fleet: a running run starts no further steps and cancels the member turns in
//! flight (#2036, via [`stop_signal`]), the daemon won't auto-run
//! it, and a manual `run`/`--loop` refuses. Cheap, cooperative, no commander
//! dependency. `mur fleet {stop,start} <name>`.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::store;

/// Sentinel file marking a fleet as stopped/disabled.
pub fn stopped_path(mur_home: &Path, name: &str) -> PathBuf {
    store::fleet_dir(mur_home, name).join(".stopped")
}

/// File name of the pause sentinel, beside [`stopped_path`]'s `.stopped`.
pub const PAUSED_FILE: &str = ".paused";

/// Sentinel naming the run an operator asked to pause (pause/resume design
/// §5.1). Operator-written only: `fleets/` is not writable by a sandboxed run,
/// and a run must not be able to un-pause itself any more than un-stop itself.
pub fn paused_path(mur_home: &Path, name: &str) -> PathBuf {
    store::fleet_dir(mur_home, name).join(PAUSED_FILE)
}

mod request;
pub(crate) use request::PAUSE_NOW_MODE;
pub use request::{PauseRequest, pause_request, paused_run_id};

/// Lock file serializing every change to the pause sentinel, beside `.paused`.
pub(crate) const PAUSED_LOCK_FILE: &str = ".paused.lock";

/// Exclusive cross-process lock over the pause sentinel, released on drop.
/// Every writer and every remover of `.paused` takes it (#2828). The lock
/// file is never deleted: removing it would let a waiter lock an unlinked
/// inode while a newcomer locks a fresh one, which is the race again.
pub(crate) fn sentinel_lock(mur_home: &Path, name: &str) -> Result<std::fs::File> {
    use anyhow::Context;
    use fs2::FileExt;
    let path = store::fleet_dir(mur_home, name).join(PAUSED_LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    file.lock_exclusive()
        .with_context(|| format!("lock {}", path.display()))?;
    Ok(file)
}

/// Remove the sentinel only while it still holds exactly the request `seen`.
/// A `pause` that landed after `seen` was read is a new request, even for the
/// same run, and must survive. Returns whether it removed the sentinel. If
/// the lock cannot be taken nothing is removed: a stale request is
/// recoverable, a lost one is not.
pub(crate) fn remove_pause_if_unchanged(mur_home: &Path, name: &str, seen: &PauseRequest) -> bool {
    remove_pause_if_unchanged_with(mur_home, name, seen, &mut || {})
}

/// [`remove_pause_if_unchanged`] with a hook run between the check and the
/// remove, still under the lock, so a test can attempt a write in that window.
/// The hook is for tests only: production always passes a no-op, through
/// `remove_pause_if_unchanged`.
pub(crate) fn remove_pause_if_unchanged_with(
    mur_home: &Path,
    name: &str,
    seen: &PauseRequest,
    between: &mut dyn FnMut(),
) -> bool {
    let Ok(_lock) = sentinel_lock(mur_home, name) else {
        return false;
    };
    if pause_request(mur_home, name).as_ref() != Some(seen) {
        return false;
    }
    between();
    std::fs::remove_file(paused_path(mur_home, name)).is_ok()
}

/// Remove the sentinel whatever it holds, under [`sentinel_lock`]. Only for
/// `stop`, which discards any pause by design (§6). If the lock cannot be
/// taken nothing is removed and the error is returned: a removal outside the
/// lock could race a writer mid-replace. An absent sentinel is not an error.
pub(crate) fn remove_pause_unconditionally(mur_home: &Path, name: &str) -> Result<()> {
    use anyhow::Context;
    let _lock = sentinel_lock(mur_home, name)?;
    let path = paused_path(mur_home, name);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Is `run_id` the run the fleet's pause sentinel names? A sentinel for another
/// run (a stale one) never pauses this one.
pub fn is_paused(mur_home: &Path, name: &str, run_id: &str) -> bool {
    paused_run_id(mur_home, name).is_some_and(|id| id == run_id)
}

/// The pause the sentinel asks of `run_id`, from ONE read of it: the run id and
/// the mode must come from the same snapshot, or a resume or rewrite landing
/// between two reads yields a reason neither snapshot held.
fn pause_reason(
    mur_home: &Path,
    name: &str,
    run_id: &str,
) -> Option<crate::executor::dag::HaltReason> {
    use crate::executor::dag::HaltReason;
    let request = pause_request(mur_home, name).filter(|r| r.run_id == run_id)?;
    Some(if request.now {
        HaltReason::PauseNow
    } else {
        HaltReason::Pause
    })
}

/// Does the fleet carry any pause sentinel, whichever run it names? The daemon
/// uses this to leave a paused fleet alone.
// Called by `mur-daemon` (a separate crate), so the `mur` bin target sees no use.
#[allow(dead_code)]
pub fn is_paused_any(mur_home: &Path, name: &str) -> bool {
    paused_path(mur_home, name).exists()
}

/// Is the fleet's kill-switch engaged?
pub fn is_stopped(mur_home: &Path, name: &str) -> bool {
    stopped_path(mur_home, name).exists()
}

/// The kill-switch as a [`StopSignal`](crate::executor::dag::StopSignal) a
/// DAG run polls at step boundaries and during in-flight member turns
/// (#2036). One `stat` per poll.
pub fn stop_signal(mur_home: &Path, name: &str) -> crate::executor::dag::StopSignal {
    let (home, name) = (mur_home.to_path_buf(), name.to_string());
    std::sync::Arc::new(move || is_stopped(&home, &name))
}

/// Directory of the cancel sentinels, beside `.stopped` / `.paused`.
pub const CANCELED_DIR: &str = ".canceled";

/// Where the per-job cancel sentinels live: `fleets/<name>/.canceled/`.
/// Operator-written only, like [`paused_path`]. Unlike `.stopped` a sentinel
/// ends a job, not the fleet: the loop goes on to the next one.
pub fn canceled_dir(mur_home: &Path, name: &str) -> PathBuf {
    store::fleet_dir(mur_home, name).join(CANCELED_DIR)
}

/// The sentinel asking to cancel `job_id`. The file NAME is the request, one
/// file per job, so clearing one job's request can never touch another's
/// (running-job cancel design §1, revision 3). Callers check `job_id` with
/// `is_single_segment` before joining it.
pub fn canceled_path(mur_home: &Path, name: &str, job_id: &str) -> PathBuf {
    canceled_dir(mur_home, name).join(job_id)
}

/// Is there a cancel request for `job_id`? One `stat`, no read or parse. An id
/// that is not a single path segment never matches.
pub fn is_cancel_for(mur_home: &Path, name: &str, job_id: &str) -> bool {
    mur_common::paths::is_single_segment(job_id)
        && canceled_path(mur_home, name, job_id)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
}

/// Ask the running loop to cancel `job_id`. Written through a uniquely named
/// temp file and persisted, so a reader never sees half a sentinel and two
/// concurrent requests never share a temp file. Idempotent.
pub fn request_cancel(mur_home: &Path, name: &str, job_id: &str) -> Result<()> {
    use std::io::Write;
    anyhow::ensure!(
        mur_common::paths::is_single_segment(job_id),
        "job id '{job_id}' is not a single path segment"
    );
    let dir = canceled_dir(mur_home, name);
    std::fs::create_dir_all(&dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    writeln!(tmp, "requested_at: {}", chrono::Utc::now().to_rfc3339())?;
    tmp.as_file().sync_all()?;
    tmp.persist(canceled_path(mur_home, name, job_id))
        .map_err(|e| e.error)?;
    Ok(())
}

/// Remove the cancel request for `job_id`, and only that one. `Ok(false)` when
/// there was none: the CLI's "finished first" path and the loop may both clear
/// it. Any other error is returned.
pub fn clear_cancel(mur_home: &Path, name: &str, job_id: &str) -> Result<bool> {
    if !mur_common::paths::is_single_segment(job_id) {
        return Ok(false);
    }
    remove_if_present(&canceled_path(mur_home, name, job_id))
}

/// Remove the requests in `listed` for which `moot(id)` holds, and nothing
/// else. The caller lists the requests FIRST and judges them against state
/// read after, so a request written after the listing is never touched: it is
/// not in `listed`. A request re-persisted under a listed name is removed only
/// if `moot` still says its job cannot run, which a terminal job never
/// un-says. An id that is not a single path segment is skipped. Returns how
/// many it removed.
pub fn clear_listed_cancels(
    mur_home: &Path,
    name: &str,
    listed: &[String],
    moot: impl Fn(&str) -> bool,
) -> Result<usize> {
    let mut removed = 0;
    for id in listed {
        if !mur_common::paths::is_single_segment(id) || !moot(id) {
            continue;
        }
        if remove_if_present(&canceled_path(mur_home, name, id))? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// The job ids with a cancel request on disk, in no particular order. Same
/// filter as the sweep: single-segment regular files only.
pub fn cancel_requests(mur_home: &Path, name: &str) -> Result<Vec<String>> {
    Ok(request_entries(mur_home, name)?
        .into_iter()
        .map(|(id, _)| id)
        .collect())
}

fn request_entries(mur_home: &Path, name: &str) -> Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(canceled_dir(mur_home, name)) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if mur_common::paths::is_single_segment(&id) && entry.file_type().is_ok_and(|t| t.is_file())
        {
            out.push((id, entry.path()));
        }
    }
    Ok(out)
}

/// `remove_file`, with an already-absent file reported as `Ok(false)`.
fn remove_if_present(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Did a cancel for the scoped job decide the halt? Set only when Cancel is
/// the reason at the first halting poll (a cancel outranks a limit or a pause
/// pending at that same poll): that poll is the one the executor halted on.
/// Never cleared, so the loop reads one consistent answer after the executor
/// returns instead of re-reading a file that may be gone by then. A cancel
/// that lands after a halt that interrupts the turn decided (a cap, a stop,
/// `pause --now`) never sets it, even once that halt is lifted: the executor
/// already stopped for the other reason, and the request is left for the next
/// iteration that claims the job. A graceful pause does not interrupt the
/// turn, so it decides nothing and a later cancel still sets it.
#[derive(Debug, Clone, Default)]
pub struct CancelLatch(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl CancelLatch {
    pub fn is_set(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn set(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// What one halt signal watches.
pub struct HaltScope<'a> {
    /// The outer run id a pause sentinel must name.
    pub run_id: &'a str,
    /// The job a cancel sentinel must name. `None`: cancel can never fire.
    pub job_id: Option<&'a str>,
    /// Gates only the pause half; a cancel needs no checkpoint.
    pub pausable: bool,
    /// A further signal (the cost cap), consulted after cancel and before pause.
    pub inner: Option<crate::executor::dag::HaltSignal>,
}

/// Test-only: how many times the halt signals built over a home have been
/// polled, so a test can order its steps on an observed poll, not a sleep.
#[cfg(test)]
pub(crate) mod poll_count {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    static POLLS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);

    pub(super) fn bump(home: &Path) {
        let mut m = POLLS.lock().unwrap_or_else(|e| e.into_inner());
        *m.entry(home.to_path_buf()).or_default() += 1;
    }

    pub(crate) fn get(home: &Path) -> usize {
        let m = POLLS.lock().unwrap_or_else(|e| e.into_inner());
        m.get(home).copied().unwrap_or(0)
    }
}

/// Stop, cancel, a limit and a pause, as one signal a DAG run polls. Precedence,
/// highest first: Stop, Cancel, the inner signal (a limit), Pause, decided at
/// the first poll that reports a reason: that is the poll the executor halts
/// on. Only a reason that interrupts the turn decides (a graceful pause waits
/// the turn out, so it does not). After that, Stop still outranks everything,
/// but a Cancel never takes over a halt a limit or `pause --now` decided.
/// When Cancel decided it, the latch is set and the signal keeps reporting it even if the sentinel
/// disappears, so the executor's several polls per outcome cannot disagree.
/// Once `pause --now` decided it, a later graceful sentinel for the run still
/// reports `PauseNow`: the turns were already cancelled, and rewriting the
/// sentinel cannot take that back.
pub fn halt_signal(
    mur_home: &Path,
    name: &str,
    scope: HaltScope<'_>,
) -> (crate::executor::dag::HaltSignal, CancelLatch) {
    use crate::executor::dag::HaltReason;
    let (home, name) = (mur_home.to_path_buf(), name.to_string());
    let run_id = scope.run_id.to_string();
    let job_id = scope.job_id.map(str::to_string);
    let (pausable, inner) = (scope.pausable, scope.inner);
    let latch = CancelLatch::default();
    let seen = latch.clone();
    // The first reason reported: the one the executor halted on.
    let decided = std::sync::Mutex::new(None::<HaltReason>);
    let signal: crate::executor::dag::HaltSignal = std::sync::Arc::new(move || {
        let mut first = decided.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = if is_stopped(&home, &name) {
            Some(HaltReason::Stop)
        } else if seen.is_set() {
            Some(HaltReason::Cancel)
        } else {
            let other = inner.as_ref().and_then(|i| i()).or_else(|| {
                let pause = pausable
                    .then(|| pause_reason(&home, &name, &run_id))
                    .flatten();
                // A cancelling pause already decided is never downgraded.
                match (pause, first.as_ref()) {
                    (Some(HaltReason::Pause), Some(HaltReason::PauseNow)) => {
                        Some(HaltReason::PauseNow)
                    }
                    (pause, _) => pause,
                }
            });
            // A cancel outranks a limit or a pause pending at the same poll,
            // but never takes over a halt one of them already decided, even
            // after it is lifted: the executor halted on that reason. A
            // graceful pause decides nothing yet (it never cancels the turn
            // in flight), so a cancel arriving while it waits still lands.
            let may_cancel = first.is_none();
            if may_cancel
                && job_id
                    .as_deref()
                    .is_some_and(|j| is_cancel_for(&home, &name, j))
            {
                seen.set();
                Some(HaltReason::Cancel)
            } else {
                other
            }
        };
        if first.is_none() && fresh.as_ref().is_some_and(HaltReason::interrupts_turn) {
            *first = fresh.clone();
        }
        #[cfg(test)]
        poll_count::bump(&home);
        fresh
    });
    (signal, latch)
}

/// What the router's planning turn polls once a job is claimed: the
/// kill-switch, or a cancel naming `job_id`. Built on [`halt_signal`] (no
/// pause, no inner limit), so Stop still outranks Cancel and the latch says
/// which one ended the turn: it is set only by a cancel seen while the
/// kill-switch was not engaged.
pub fn planning_signal(
    mur_home: &Path,
    name: &str,
    job_id: Option<&str>,
) -> (crate::executor::dag::StopSignal, CancelLatch) {
    let scope = HaltScope {
        run_id: "",
        job_id,
        pausable: false,
        inner: None,
    };
    let (halt, latch) = halt_signal(mur_home, name, scope);
    (std::sync::Arc::new(move || halt().is_some()), latch)
}

/// `mur fleet stop <name>` — engage the kill-switch (idempotent). `load_fleet`
/// validates the name (slug) and that the fleet exists.
pub fn cmd_fleet_stop(mur_home: &Path, name: &str) -> Result<()> {
    let _ = store::load_fleet(mur_home, name)?;
    // `.stopped` first: a resume racing this sees it and refuses (design §6).
    std::fs::write(stopped_path(mur_home, name), "stopped\n")?;
    if super::loop_run::resume::end_paused_run(mur_home, name) {
        println!("Fleet '{name}': the paused run is discarded and its job canceled.");
    }
    println!(
        "Fleet '{name}' stopped: auto-run disabled; a running run starts no further steps and cancels member turns in flight. Re-enable with `mur fleet start {name}`."
    );
    Ok(())
}

/// `mur fleet start <name>` — clear the kill-switch (idempotent).
pub fn cmd_fleet_start(mur_home: &Path, name: &str) -> Result<()> {
    let _ = store::load_fleet(mur_home, name)?;
    let p = stopped_path(mur_home, name);
    if p.exists() {
        std::fs::remove_file(&p)?;
    }
    println!("Fleet '{name}' started: kill-switch cleared.");
    Ok(())
}

#[cfg(test)]
mod tests;
