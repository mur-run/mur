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

/// The `run_id` the pause sentinel targets, if the sentinel exists and parses.
pub fn paused_run_id(mur_home: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(paused_path(mur_home, name)).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("run_id:"))
        .map(|v| v.trim().to_string())
        // The id becomes a path segment under the fleet's tree.
        .filter(|v| mur_common::paths::is_single_segment(v))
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

/// File name of the cancel sentinel, beside `.stopped` / `.paused`.
pub const CANCELED_FILE: &str = ".canceled";

/// Sentinel naming the one job an operator asked to cancel while it runs.
/// Operator-written only, like [`paused_path`]. Unlike `.stopped` it ends a
/// job, not the fleet: the loop goes on to the next one.
pub fn canceled_path(mur_home: &Path, name: &str) -> PathBuf {
    store::fleet_dir(mur_home, name).join(CANCELED_FILE)
}

/// The job id the cancel sentinel targets, if the sentinel exists and parses.
/// The id must be a single path segment, the same filter as [`paused_run_id`].
pub fn canceled_job_id(mur_home: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(canceled_path(mur_home, name)).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("job_id:"))
        .map(|v| v.trim().to_string())
        .filter(|v| mur_common::paths::is_single_segment(v))
}

/// Does the cancel sentinel name `job_id`? A sentinel for another job (a stale
/// one) never cancels this one.
pub fn is_cancel_for(mur_home: &Path, name: &str, job_id: &str) -> bool {
    canceled_job_id(mur_home, name).is_some_and(|id| id == job_id)
}

/// Ask the running loop to cancel `job_id`: temp file + rename, so a reader
/// never sees half a sentinel. One cancel is pending at a time; a second
/// request replaces the first.
// Called by `mur fleet cancel` (wired in a later PR of the cancel series).
#[allow(dead_code)]
pub fn request_cancel(mur_home: &Path, name: &str, job_id: &str) -> Result<()> {
    anyhow::ensure!(
        mur_common::paths::is_single_segment(job_id),
        "job id '{job_id}' is not a single path segment"
    );
    let sentinel = canceled_path(mur_home, name);
    let body = format!(
        "job_id: {job_id}\nrequested_at: {}\n",
        chrono::Utc::now().to_rfc3339()
    );
    let tmp = sentinel.with_extension("tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &sentinel)?;
    Ok(())
}

/// Remove the cancel sentinel, but only when it names `job_id`: a request for
/// a later job must survive this job's cleanup. Returns whether it removed one.
// Called by the loop's claim-time sweep (wired in a later PR of the cancel series).
#[allow(dead_code)]
pub fn clear_cancel_if(mur_home: &Path, name: &str, job_id: &str) -> bool {
    is_cancel_for(mur_home, name, job_id)
        && std::fs::remove_file(canceled_path(mur_home, name)).is_ok()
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
        assert_eq!(canceled_job_id(home, "dev"), None);
        request_cancel(home, "dev", "job-1").unwrap();
        assert_eq!(canceled_job_id(home, "dev").as_deref(), Some("job-1"));
        assert!(is_cancel_for(home, "dev", "job-1"));
        assert!(!is_cancel_for(home, "dev", "job-2"));
        // A second request replaces the first; no temp file is left behind.
        request_cancel(home, "dev", "job-2").unwrap();
        assert_eq!(canceled_job_id(home, "dev").as_deref(), Some("job-2"));
        assert!(!canceled_path(home, "dev").with_extension("tmp").exists());
    }

    #[test]
    fn a_cancel_sentinel_naming_a_path_is_not_a_job_id() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        for bad in ["../x", "a/b", ".."] {
            std::fs::write(canceled_path(home, "dev"), format!("job_id: {bad}\n")).unwrap();
            assert_eq!(canceled_job_id(home, "dev"), None, "{bad}");
        }
        assert!(request_cancel(home, "dev", "../x").is_err());
    }

    #[test]
    fn clear_cancel_if_removes_only_a_sentinel_naming_that_job() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        request_cancel(home, "dev", "job-2").unwrap();
        // A request for a later job survives the earlier job's cleanup.
        assert!(!clear_cancel_if(home, "dev", "job-1"));
        assert!(canceled_path(home, "dev").exists());
        assert!(clear_cancel_if(home, "dev", "job-2"));
        assert!(!canceled_path(home, "dev").exists());
        assert!(
            !clear_cancel_if(home, "dev", "job-2"),
            "idempotent on absent"
        );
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
        std::fs::remove_file(canceled_path(home, "dev")).unwrap();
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
