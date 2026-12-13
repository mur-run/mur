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

/// One `pause` request as the sentinel records it. `request_id` is a fresh
/// nonce per `pause` call, so two requests for the same run are still told
/// apart; a sentinel written before it existed carries none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseRequest {
    pub run_id: String,
    pub request_id: Option<String>,
}

/// The pause request the sentinel holds, if it exists and parses.
pub fn pause_request(mur_home: &Path, name: &str) -> Option<PauseRequest> {
    let text = std::fs::read_to_string(paused_path(mur_home, name)).ok()?;
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|v| v.trim().to_string())
    };
    let run_id = field("run_id:")
        // The id becomes a path segment under the fleet's tree.
        .filter(|v| mur_common::paths::is_single_segment(v))?;
    Some(PauseRequest {
        run_id,
        request_id: field("request_id:"),
    })
}

/// The `run_id` the pause sentinel targets, if the sentinel exists and parses.
pub fn paused_run_id(mur_home: &Path, name: &str) -> Option<String> {
    pause_request(mur_home, name).map(|r| r.run_id)
}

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
// Called by `mur fleet cancel` (wired in a later PR of the cancel series).
#[allow(dead_code)]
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
// Called by the loop after the executor returns (wired in a later PR).
#[allow(dead_code)]
pub fn clear_cancel(mur_home: &Path, name: &str, job_id: &str) -> Result<bool> {
    if !mur_common::paths::is_single_segment(job_id) {
        return Ok(false);
    }
    remove_if_present(&canceled_path(mur_home, name, job_id))
}

/// Remove every cancel request except `keep`'s. Called when the loop claims a
/// job: any other request names a job that is no longer running.
///
/// The one guarantee is that `keep`'s request is never removed. A request for
/// any other job written while the sweep runs may or may not survive: the
/// directory is read lazily, so a new file can show up in the listing and be
/// removed, and a request re-persisted under a name already listed is replaced
/// by the rename and then removed. Either way it names a job that is not
/// running, so losing it is harmless. Skips entries that are not
/// single-segment regular files (an in-flight temp file is named `.tmp…` and
/// is skipped). Returns how many it removed.
// Called by the loop's claim-time sweep (wired in a later PR).
#[allow(dead_code)]
pub fn clear_stale_cancels(mur_home: &Path, name: &str, keep: Option<&str>) -> Result<usize> {
    let entries = match std::fs::read_dir(canceled_dir(mur_home, name)) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(id) = file_name.to_str() else {
            continue;
        };
        if !mur_common::paths::is_single_segment(id)
            || keep == Some(id)
            || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        if remove_if_present(&entry.path())? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// `remove_file`, with an already-absent file reported as `Ok(false)`.
fn remove_if_present(path: &Path) -> Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Did a cancel for the scoped job ever fire? Set by the signal the first
/// time it sees the sentinel, and never cleared, so the loop reads one
/// consistent answer after the executor returns instead of re-reading a file
/// that may be gone by then.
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

/// Stop, cancel, a limit and a pause, as one signal a DAG run polls. Precedence,
/// highest first: Stop, Cancel, the inner signal (a limit), Pause. Once a
/// cancel has been seen the latch stays set and the signal keeps reporting it
/// even if the sentinel disappears, so the executor's several polls per outcome
/// cannot disagree.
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
    let signal: crate::executor::dag::HaltSignal = std::sync::Arc::new(move || {
        if is_stopped(&home, &name) {
            return Some(HaltReason::Stop);
        }
        if seen.is_set()
            || job_id
                .as_deref()
                .is_some_and(|j| is_cancel_for(&home, &name, j))
        {
            seen.set();
            return Some(HaltReason::Cancel);
        }
        if let Some(r) = inner.as_ref().and_then(|i| i()) {
            return Some(r);
        }
        (pausable && is_paused(&home, &name, &run_id)).then_some(HaltReason::Pause)
    });
    (signal, latch)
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
mod tests {
    use super::*;
    use mur_common::fleet::Fleet;

    fn save_dev(home: &Path) {
        store::save_fleet(
            home,
            &Fleet {
                name: "dev".into(),
                display_name: String::new(),
                goal: "g".into(),
                router: None,
                members: vec!["pm".into()],
                channel_id: "fleet-dev".into(),
                procedure: vec![],
                team_id: None,
                rules: vec![],
                skills: vec![],
                loop_cfg: None,
                parallel: None,
                hitl: None,
                requires_programs: vec![],
                limits: None,
                needs: vec![],
            },
        )
        .unwrap();
    }

    #[test]
    fn stop_start_toggles_sentinel() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        assert!(!is_stopped(home, "dev"));
        cmd_fleet_stop(home, "dev").unwrap();
        assert!(is_stopped(home, "dev"));
        cmd_fleet_stop(home, "dev").unwrap(); // idempotent
        assert!(is_stopped(home, "dev"));
        cmd_fleet_start(home, "dev").unwrap();
        assert!(!is_stopped(home, "dev"));
        cmd_fleet_start(home, "dev").unwrap(); // idempotent on absent
        assert!(!is_stopped(home, "dev"));
    }

    fn write_pause(home: &Path, run_id: &str) {
        std::fs::write(
            paused_path(home, "dev"),
            format!("run_id: {run_id}\nrequested_at: t\n"),
        )
        .unwrap();
    }

    #[test]
    fn is_paused_matches_only_the_run_it_names() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        assert!(!is_paused(home, "dev", "r1"));
        assert!(!is_paused_any(home, "dev"));
        write_pause(home, "r1");
        assert!(is_paused(home, "dev", "r1"));
        // A stale sentinel for another run never pauses this one.
        assert!(!is_paused(home, "dev", "r2"));
        assert!(is_paused_any(home, "dev"));
        assert_eq!(paused_run_id(home, "dev").as_deref(), Some("r1"));
    }

    fn scope(run_id: &str) -> HaltScope<'_> {
        HaltScope {
            run_id,
            job_id: None,
            pausable: true,
            inner: None,
        }
    }

    #[test]
    fn halt_signal_fires_on_either_sentinel_and_reports_stop_over_pause() {
        use crate::executor::dag::HaltReason;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        let (sig, _) = halt_signal(home, "dev", scope("r1"));
        assert_eq!(sig(), None);
        write_pause(home, "r1");
        assert_eq!(sig(), Some(HaltReason::Pause));
        // Both set: stop is reported, never pause.
        cmd_fleet_stop(home, "dev").unwrap();
        assert_eq!(sig(), Some(HaltReason::Stop));
        // Negative control: a pause for another run does not fire.
        cmd_fleet_start(home, "dev").unwrap();
        assert_eq!(halt_signal(home, "dev", scope("r2")).0(), None);
    }

    #[test]
    fn stop_unknown_fleet_errors() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(cmd_fleet_stop(tmp.path(), "nope").is_err());
    }

    #[test]
    fn a_pause_sentinel_naming_a_path_is_not_a_run_id() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        let p = paused_path(home, "dev");
        for bad in ["../x", "a/b", ".."] {
            std::fs::write(&p, format!("run_id: {bad}\n")).unwrap();
            assert_eq!(paused_run_id(home, "dev"), None, "{bad}");
        }
        std::fs::write(&p, "run_id: fleet-dev-1\n").unwrap();
        assert_eq!(paused_run_id(home, "dev").as_deref(), Some("fleet-dev-1"));
    }

    fn cancel_scope<'a>(run_id: &'a str, job: &'a str, pausable: bool) -> HaltScope<'a> {
        HaltScope {
            run_id,
            job_id: Some(job),
            pausable,
            inner: None,
        }
    }

    #[test]
    fn a_cancel_sentinel_round_trips_and_names_only_its_job() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        assert!(!is_cancel_for(home, "dev", "job-1"));
        request_cancel(home, "dev", "job-1").unwrap();
        assert!(is_cancel_for(home, "dev", "job-1"));
        assert!(!is_cancel_for(home, "dev", "job-2"));
        // Idempotent, and a second job's request does not replace the first.
        request_cancel(home, "dev", "job-1").unwrap();
        request_cancel(home, "dev", "job-2").unwrap();
        assert!(is_cancel_for(home, "dev", "job-1"));
        assert!(is_cancel_for(home, "dev", "job-2"));
        assert_eq!(
            sentinel_names(home),
            ["job-1", "job-2"],
            "no temp file left"
        );
    }

    fn sentinel_names(home: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(canceled_dir(home, "dev"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_job_id_naming_a_path_is_never_a_request() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        for bad in ["../x", "a/b", "..", ""] {
            assert!(request_cancel(home, "dev", bad).is_err(), "{bad}");
            assert!(!is_cancel_for(home, "dev", bad), "{bad}");
            assert!(!clear_cancel(home, "dev", bad).unwrap(), "{bad}");
        }
    }

    #[test]
    fn clear_cancel_removes_only_that_jobs_request() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        request_cancel(home, "dev", "job-2").unwrap();
        // A request for a later job survives the earlier job's cleanup.
        assert!(!clear_cancel(home, "dev", "job-1").unwrap());
        assert!(is_cancel_for(home, "dev", "job-2"));
        assert!(clear_cancel(home, "dev", "job-2").unwrap());
        assert!(!is_cancel_for(home, "dev", "job-2"));
        assert!(
            !clear_cancel(home, "dev", "job-2").unwrap(),
            "absent is Ok(false), not an error"
        );
    }

    /// The order review of #2821 found losing a request in the single-file
    /// form: J1's request is stale, the loop claims J2, the operator asks to
    /// cancel J2, then the claim-time sweep runs.
    #[test]
    fn the_claim_time_sweep_never_loses_a_request_for_the_claimed_job() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        request_cancel(home, "dev", "job-1").unwrap();
        request_cancel(home, "dev", "job-2").unwrap();
        assert_eq!(clear_stale_cancels(home, "dev", Some("job-2")).unwrap(), 1);
        assert!(!is_cancel_for(home, "dev", "job-1"));
        assert!(is_cancel_for(home, "dev", "job-2"));
        // No directory yet is not an error.
        let fresh = tempfile::tempdir().unwrap();
        save_dev(fresh.path());
        assert_eq!(clear_stale_cancels(fresh.path(), "dev", None).unwrap(), 0);
    }

    #[test]
    fn the_sweep_skips_entries_that_are_not_requests() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        request_cancel(home, "dev", "job-1").unwrap();
        let dir = canceled_dir(home, "dev");
        std::fs::write(dir.join(".tmpAbC123"), "in flight").unwrap();
        std::fs::write(dir.join("not.a.segment"), "x").unwrap();
        std::fs::create_dir(dir.join("job-dir")).unwrap();
        assert_eq!(clear_stale_cancels(home, "dev", None).unwrap(), 1);
        assert_eq!(
            sentinel_names(home),
            [".tmpAbC123", "job-dir", "not.a.segment"]
        );
    }

    #[test]
    fn concurrent_requests_for_distinct_jobs_all_land() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        save_dev(&home);
        let ids: Vec<String> = (0..16).map(|i| format!("job-{i:02}")).collect();
        std::thread::scope(|s| {
            for id in &ids {
                let home = &home;
                s.spawn(move || request_cancel(home, "dev", id).unwrap());
            }
        });
        assert_eq!(sentinel_names(&home), ids, "every request, no temp file");
    }

    #[test]
    fn a_cancel_outranks_pause_and_limit_and_is_outranked_only_by_stop() {
        use crate::executor::dag::HaltReason;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        let limit: crate::executor::dag::HaltSignal =
            std::sync::Arc::new(|| Some(HaltReason::Limit("cap".into())));
        let scope = HaltScope {
            inner: Some(limit),
            ..cancel_scope("r1", "job-1", true)
        };
        let (sig, latch) = halt_signal(home, "dev", scope);
        // Limit outranks pause.
        write_pause(home, "r1");
        assert_eq!(sig(), Some(HaltReason::Limit("cap".into())));
        assert!(!latch.is_set());
        // Cancel outranks both.
        request_cancel(home, "dev", "job-1").unwrap();
        assert_eq!(sig(), Some(HaltReason::Cancel));
        assert!(latch.is_set());
        // Stop outranks cancel.
        cmd_fleet_stop(home, "dev").unwrap();
        assert_eq!(sig(), Some(HaltReason::Stop));
    }

    #[test]
    fn the_latch_keeps_reporting_cancel_after_the_sentinel_is_gone() {
        use crate::executor::dag::HaltReason;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        let (sig, latch) = halt_signal(home, "dev", cancel_scope("r1", "job-1", true));
        assert_eq!(sig(), None);
        request_cancel(home, "dev", "job-1").unwrap();
        assert_eq!(sig(), Some(HaltReason::Cancel));
        std::fs::remove_file(canceled_path(home, "dev", "job-1")).unwrap();
        assert_eq!(sig(), Some(HaltReason::Cancel), "one outcome, one answer");
        assert!(latch.is_set());
    }

    #[test]
    fn cancel_fires_even_when_the_run_is_not_pausable() {
        use crate::executor::dag::HaltReason;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        let (sig, _) = halt_signal(home, "dev", cancel_scope("r1", "job-1", false));
        // Pause is skipped when not pausable...
        write_pause(home, "r1");
        assert_eq!(sig(), None);
        // ...but a cancel still fires.
        request_cancel(home, "dev", "job-1").unwrap();
        assert_eq!(sig(), Some(HaltReason::Cancel));
    }

    #[test]
    fn a_stale_cancel_for_another_job_never_fires_and_none_scope_never_cancels() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        request_cancel(home, "dev", "job-old").unwrap();
        let (sig, latch) = halt_signal(home, "dev", cancel_scope("r1", "job-new", true));
        assert_eq!(sig(), None);
        assert!(!latch.is_set());
        let (sig, _) = halt_signal(home, "dev", scope("r1"));
        assert_eq!(sig(), None, "job_id: None can never cancel");
    }
}
