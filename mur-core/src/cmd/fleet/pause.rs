//! `mur fleet pause <name>` (pause/resume design §4).
//!
//! The command writes the `.paused` sentinel naming the live run, then waits
//! for the run to answer: either its process exits having written a
//! checkpoint (success), or it says it cannot be paused (refusal, sentinel
//! removed, the run keeps going). It never returns success without a
//! checkpoint on disk.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::loop_run::{checkpoint, run_lock};
use super::{control, progress, store};

/// How long `pause` waits for the run to reach a safe point. A member turn can
/// take minutes, but the DAG polls the halt signal every second and cancels
/// it, so this only has to cover that cancel plus the checkpoint write.
const PAUSE_WAIT: Duration = Duration::from_secs(120);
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
pub fn cmd_fleet_pause(mur_home: &Path, name: &str) -> Result<()> {
    let done = pause_fleet(mur_home, name, &mut |line| println!("{line}"))?;
    println!("{done}");
    Ok(())
}

/// Pause `name` and wait for the safe point, without writing to stdout.
/// `progress` receives the interim "pausing…" line; the returned string is
/// the final operator message. For callers that own the terminal (murmur's
/// TUI), where a `println!` would tear the screen. Blocks for up to
/// [`PAUSE_WAIT`], so async callers must run it on a blocking thread.
pub fn pause_fleet(mur_home: &Path, name: &str, progress: &mut dyn FnMut(&str)) -> Result<String> {
    let _ = store::load_fleet(mur_home, name)?;
    match verdict(mur_home, name) {
        Verdict::Refuse(msg) => bail!("{msg}"),
        Verdict::AlreadyPaused => Ok(format!(
            "Fleet '{name}' is already paused. Continue it with `mur fleet resume {name}`."
        )),
        Verdict::Pause { run_id } => request_pause(mur_home, name, &run_id, progress),
    }
}

/// How a finished temp file is moved over the sentinel. A seam so tests can
/// force an overlap, a contended replace, or a failure deterministically.
type Persist<'a> =
    dyn FnMut(tempfile::NamedTempFile, &Path) -> Result<(), tempfile::PersistError> + 'a;

/// Atomically write the pause sentinel naming `run_id`. Each writer gets its
/// own uniquely named temp file in the fleet dir, so two concurrent `pause`
/// calls cannot interleave their bytes or race each other's rename (#2828).
fn write_pause_sentinel(mur_home: &Path, name: &str, run_id: &str) -> Result<PathBuf> {
    write_pause_sentinel_with(mur_home, name, run_id, &mut |tmp, target| {
        tmp.persist(target).map(|_| ())
    })
}

fn write_pause_sentinel_with(
    mur_home: &Path,
    name: &str,
    run_id: &str,
    persist: &mut Persist<'_>,
) -> Result<PathBuf> {
    let sentinel = control::paused_path(mur_home, name);
    let dir = sentinel
        .parent()
        .ok_or_else(|| anyhow::anyhow!("pause sentinel has no parent dir"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    write!(
        tmp,
        "run_id: {run_id}\nrequested_at: {}\n",
        chrono::Utc::now().to_rfc3339()
    )?;
    tmp.as_file().sync_all()?;
    persist_with_retry(tmp, &sentinel, cfg!(windows), PERSIST_RETRY_BUDGET, persist)?;
    Ok(sentinel)
}

/// Wall-clock budget for retrying a contended sentinel replace on Windows.
/// A deadline, not a count, so coarse sleep granularity cannot stretch it.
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
            }
            Err(e) => return Err(e.error),
        }
    }
}

/// Remove the sentinel only while it still names `run_id`, the run this
/// `pause` call targeted. Another `pause` may have replaced it meanwhile:
///
/// - for the same run it is equivalent content, and that pauser reads the
///   same refusal / stop / finished state, so it reaches the same verdict and
///   its own cleanup is a no-op (errors ignored);
/// - for a newer run it is a live request this caller must not delete, or
///   that pauser would wait on a sentinel that is gone (#2828).
///
/// A tiny check-then-remove window remains, but only between callers that
/// target the same run, where the outcome is the one described above.
fn remove_own_sentinel(mur_home: &Path, name: &str, run_id: &str) {
    if control::is_paused(mur_home, name, run_id) {
        let _ = std::fs::remove_file(control::paused_path(mur_home, name));
    }
}

fn request_pause(
    mur_home: &Path,
    name: &str,
    run_id: &str,
    progress: &mut dyn FnMut(&str),
) -> Result<String> {
    checkpoint::clear_pause_refusal(mur_home, name, run_id);
    write_pause_sentinel(mur_home, name, run_id)?;
    progress(&format!("Pausing fleet '{name}' (run {run_id})…"));

    let deadline = Instant::now() + PAUSE_WAIT;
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
                remove_own_sentinel(mur_home, name, run_id);
                bail!("fleet '{name}' cannot be paused, the run keeps going: {why}");
            }
            Poll::Stopped => {
                remove_own_sentinel(mur_home, name, run_id);
                bail!("fleet '{name}' was stopped while pausing; stop wins over pause");
            }
            Poll::Finished => {
                // The run ended without a checkpoint (it finished first, or died).
                remove_own_sentinel(mur_home, name, run_id);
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
                PAUSE_WAIT.as_secs()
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
    fn pause_with_no_running_run_is_refused_and_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let err = cmd_fleet_pause(home.path(), "dev").expect_err("nothing to pause");
        assert_eq!(format!("{err}"), "fleet 'dev' has no running run to pause");
        assert!(!control::paused_path(home.path(), "dev").exists());
    }

    #[test]
    fn pause_on_a_stopped_fleet_is_refused() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        control::cmd_fleet_stop(home.path(), "dev").unwrap();
        let err = cmd_fleet_pause(home.path(), "dev").expect_err("stopped");
        assert_eq!(
            format!("{err}"),
            "fleet 'dev' is stopped; stop wins over pause"
        );
        assert!(!control::paused_path(home.path(), "dev").exists());
    }

    fn checkpoint_for(run_id: &str) -> checkpoint::Checkpoint {
        checkpoint::Checkpoint {
            schema: checkpoint::CHECKPOINT_SCHEMA,
            run_id: run_id.into(),
            iteration_run_id: format!("{run_id}-0"),
            fleet: "dev".into(),
            iteration: 0,
            spent_usd: 0.0,
            active_elapsed_ms: 0,
            stuck_elapsed_ms: 0,
            start_seq: 0,
            job_id: None,
            goal_override: None,
            deadline_ms: 60_000,
            stuck_ms: None,
            cost_usd: None,
            hitl_unanswered: "defer".into(),
            target_cwd: None,
            procedure: vec![],
            paused_at: "t".into(),
            binary_version: "test".into(),
        }
    }

    /// Design §8.5 / §10 "Stale sentinel": the lock is held on the first
    /// look, then the loop checkpoints and releases it before the second.
    /// That run paused; `pause` must say so, not "finished".
    #[test]
    fn a_run_that_checkpoints_while_pause_looks_is_reported_paused() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let mut calls = 0;
        let mut is_held = || {
            calls += 1;
            if calls == 1 {
                return true;
            }
            checkpoint::save(home.path(), &checkpoint_for("r1")).unwrap();
            false
        };
        assert_eq!(poll(home.path(), "dev", "r1", &mut is_held), Poll::Paused);
    }

    /// Negative control: the lock goes away with no checkpoint — finished.
    #[test]
    fn a_run_that_exits_without_a_checkpoint_is_reported_finished() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let mut calls = 0;
        let mut is_held = || {
            calls += 1;
            calls == 1
        };
        assert_eq!(poll(home.path(), "dev", "r1", &mut is_held), Poll::Finished);
    }

    #[test]
    fn phase_is_paused_only_once_the_record_says_so() {
        use crate::run_status::{RUN_SCHEMA, RunKind, RunState, State};
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        save_dev(h);
        assert_eq!(phase(h, "dev"), PausePhase::None, "no sentinel");
        std::fs::write(control::paused_path(h, "dev"), "run_id: r1\n").unwrap();
        // Sentinel, no live run, no Paused record: nothing is pausing.
        assert_eq!(phase(h, "dev"), PausePhase::None);
        let now = chrono::Utc::now();
        let rec = RunState {
            schema: RUN_SCHEMA,
            run_id: "r1".into(),
            // A fleet run is recorded in its fleet's tree (#2316).
            channel_id: Some("fleet-dev".into()),
            kind: RunKind::Fleet,
            label: "fleet dev loop".into(),
            pid: 1,
            started_at: now,
            last_heartbeat_at: Some(now),
            state: State::Paused,
            steps: vec![],
            blocked_on: None,
            binary_version: "test".into(),
            build_sha: String::new(),
        };
        crate::run_status::store::save(h, &rec).unwrap();
        assert_eq!(phase(h, "dev"), PausePhase::Paused);
        // A sentinel for another run never reads as this fleet being paused
        // by r1's record.
        std::fs::write(control::paused_path(h, "dev"), "run_id: r2\n").unwrap();
        assert_eq!(phase(h, "dev"), PausePhase::None);
    }

    /// #2554: a crashed loop leaves progress with no `finished_at`. A one-shot
    /// run then holds the lock, but it writes no progress and reads no pause
    /// marker, so that stale record must not make it the run to pause.
    #[test]
    fn a_one_shot_run_over_a_crashed_loops_progress_is_not_pausable() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        save_dev(h);
        unfinished_progress("r1").save(h, "dev");
        let lock = run_lock::acquire_one_shot(h, "dev").unwrap();
        assert!(!pausable(h, "dev"));
        let err = cmd_fleet_pause(h, "dev").expect_err("a one-shot cannot be paused");
        assert_eq!(
            format!("{err}"),
            "fleet 'dev' is on a one-shot run, which cannot be paused; only a `--loop` run can"
        );
        assert!(
            !control::paused_path(h, "dev").exists(),
            "no pause marker for a run that will never read it"
        );
        drop(lock);
    }

    /// #2554 review: the same, with pause landing after the one-shot took the
    /// run lock but before it rewrote the crashed loop's owner file.
    #[test]
    fn a_one_shot_is_not_pausable_before_its_owner_file_is_written() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        save_dev(h);
        drop(run_lock::acquire(h, "dev").unwrap());
        unfinished_progress("r1").save(h, "dev");
        let lock = run_lock::acquire_one_shot_before_owner_write(h, "dev");
        assert!(!pausable(h, "dev"));
        cmd_fleet_pause(h, "dev").expect_err("a one-shot cannot be paused");
        assert!(!control::paused_path(h, "dev").exists());
        drop(lock);
    }

    fn unfinished_progress(run_id: &str) -> crate::cmd::fleet::progress::RunProgress {
        crate::cmd::fleet::progress::RunProgress {
            schema_version: 1,
            run_id: run_id.into(),
            question: "g".into(),
            started_at: "t".into(),
            finished_at: None,
            outcome: None,
            iteration: 0,
            model: None,
            budget_usd: None,
            spend_usd: 0.0,
            billable: None,
            steps: vec![],
            artifact_path: None,
            error: None,
            paused_at: None,
        }
    }

    /// A goal-mode loop holds the run lock and writes progress but queues no
    /// job: it must still read as pausable, or the Hub never offers Pause.
    #[test]
    fn a_goal_loop_with_no_jobs_is_pausable_while_it_holds_the_lock() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        save_dev(h);
        assert!(!pausable(h, "dev"), "no run");
        unfinished_progress("r1").save(h, "dev");
        assert!(
            super::super::jobs::list_jobs(h, "dev")
                .unwrap_or_default()
                .is_empty()
        );
        assert!(!pausable(h, "dev"), "progress alone is not a live run");
        let lock = run_lock::acquire(h, "dev").unwrap();
        assert!(pausable(h, "dev"));
        control::cmd_fleet_stop(h, "dev").unwrap();
        assert!(!pausable(h, "dev"), "stop wins over pause");
        drop(lock);
    }

    #[test]
    fn pause_unknown_fleet_errors() {
        let home = tempfile::tempdir().unwrap();
        assert!(cmd_fleet_pause(home.path(), "nope").is_err());
    }

    /// Names of leftover temp files in the fleet dir. A directory read error
    /// fails the test instead of silently shrinking the list.
    fn leftover_tmp(home: &Path) -> Vec<String> {
        let dir = store::fleet_dir(home, "dev");
        std::fs::read_dir(&dir)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap()
            .into_iter()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".tmp") || n.ends_with(".tmp"))
            .collect()
    }

    fn denied(tmp: tempfile::NamedTempFile) -> tempfile::PersistError {
        tempfile::PersistError {
            error: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            file: tmp,
        }
    }

    fn target_in(home: &Path) -> PathBuf {
        let target = control::paused_path(home, "dev");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        target
    }

    /// #2828 deterministic overlap: both writers hold their finished temp file
    /// at the same moment (the barrier sits inside the persist seam), so the
    /// old shared `<sentinel>.tmp` could not have served both.
    #[test]
    fn two_writers_hold_distinct_temp_files_at_the_same_time() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let barrier = std::sync::Barrier::new(2);
        let seen_together = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for id in ["run-a", "run-b"] {
                let (h, barrier, seen) = (home.path(), &barrier, &seen_together);
                s.spawn(move || {
                    write_pause_sentinel_with(h, "dev", id, &mut |tmp, target| {
                        barrier.wait();
                        seen.fetch_max(leftover_tmp(h).len(), std::sync::atomic::Ordering::SeqCst);
                        barrier.wait();
                        tmp.persist(target).map(|_| ())
                    })
                    .expect("write must not fail");
                });
            }
        });
        assert_eq!(
            seen_together.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "both temp files must coexist before either persists"
        );
        let got = control::paused_run_id(home.path(), "dev").expect("sentinel parses");
        assert!(got == "run-a" || got == "run-b", "torn run_id: {got:?}");
        assert!(leftover_tmp(home.path()).is_empty());
    }

    /// A reader running throughout the writes must only ever see a complete
    /// body, never a half-written or empty sentinel.
    #[test]
    fn a_concurrent_reader_never_sees_a_torn_sentinel() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let ids: Vec<String> = (0..8).map(|i| format!("run-{i}")).collect();
        let barrier = std::sync::Barrier::new(ids.len() + 1);
        let done = std::sync::atomic::AtomicBool::new(false);
        let target = control::paused_path(home.path(), "dev");
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                barrier.wait();
                let mut reads = 0u32;
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    match std::fs::read_to_string(&target) {
                        Ok(text) => {
                            reads += 1;
                            let mut lines = text.lines();
                            let run = lines.next().unwrap_or_default();
                            let at = lines.next().unwrap_or_default();
                            assert!(
                                ids.iter().any(|i| run == format!("run_id: {i}")),
                                "torn run_id line: {text:?}"
                            );
                            assert!(at.starts_with("requested_at: "), "torn body: {text:?}");
                            assert!(text.ends_with('\n'), "unterminated body: {text:?}");
                        }
                        // Before the first write; on Windows also mid-replace.
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                            ) => {}
                        Err(e) => panic!("unexpected read error: {e}"),
                    }
                }
                reads
            });
            let writers: Vec<_> = ids
                .iter()
                .map(|id| {
                    let (h, barrier) = (home.path(), &barrier);
                    s.spawn(move || {
                        barrier.wait();
                        for _ in 0..10 {
                            write_pause_sentinel(h, "dev", id).expect("write must not fail");
                        }
                    })
                })
                .collect();
            for w in writers {
                w.join().unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            reader.join().unwrap();
        });
        let got = control::paused_run_id(home.path(), "dev").expect("sentinel parses");
        assert!(ids.contains(&got), "torn run_id: {got:?}");
        assert!(leftover_tmp(home.path()).is_empty());
    }

    #[test]
    fn a_failed_persist_leaves_the_old_sentinel_and_no_temp_file() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let target = target_in(home.path());
        std::fs::write(&target, "run_id: old\n").unwrap();
        let err = write_pause_sentinel_with(home.path(), "dev", "run-new", &mut |tmp, _| {
            Err(tempfile::PersistError {
                error: std::io::Error::other("injected"),
                file: tmp,
            })
        })
        .expect_err("persist failure must surface");
        assert!(format!("{err}").contains("injected"), "{err}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "run_id: old\n");
        assert!(leftover_tmp(home.path()).is_empty());
    }

    #[test]
    fn persist_retries_a_denied_replace_until_it_succeeds() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let target = target_in(home.path());
        let tmp = tempfile::NamedTempFile::new_in(target.parent().unwrap()).unwrap();
        let mut calls = 0;
        persist_with_retry(
            tmp,
            &target,
            true,
            Duration::from_secs(30),
            &mut |tmp, t| {
                calls += 1;
                if calls <= 3 {
                    Err(denied(tmp))
                } else {
                    tmp.persist(t).map(|_| ())
                }
            },
        )
        .expect("retry must reach the successful replace");
        assert_eq!(calls, 4);
        assert!(target.exists());
        assert!(leftover_tmp(home.path()).is_empty());
    }

    #[test]
    fn persist_gives_up_when_the_retry_budget_is_spent() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let target = target_in(home.path());
        let tmp = tempfile::NamedTempFile::new_in(target.parent().unwrap()).unwrap();
        let mut calls = 0;
        let err = persist_with_retry(tmp, &target, true, Duration::ZERO, &mut |tmp, _| {
            calls += 1;
            Err(denied(tmp))
        })
        .expect_err("an exhausted budget must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(calls, 1, "a spent budget allows no retry");
        assert!(!target.exists());
        assert!(leftover_tmp(home.path()).is_empty(), "temp file dropped");
    }

    #[test]
    fn persist_does_not_retry_off_windows_or_on_other_errors() {
        let home = tempfile::tempdir().unwrap();
        save_dev(home.path());
        let target = target_in(home.path());
        let dir = target.parent().unwrap();

        let mut calls = 0;
        let tmp = tempfile::NamedTempFile::new_in(dir).unwrap();
        persist_with_retry(
            tmp,
            &target,
            false,
            Duration::from_secs(30),
            &mut |tmp, _| {
                calls += 1;
                Err(denied(tmp))
            },
        )
        .expect_err("denied is final when retry is off");
        assert_eq!(calls, 1);

        let mut calls = 0;
        let tmp = tempfile::NamedTempFile::new_in(dir).unwrap();
        persist_with_retry(
            tmp,
            &target,
            true,
            Duration::from_secs(30),
            &mut |tmp, _| {
                calls += 1;
                Err(tempfile::PersistError {
                    error: std::io::Error::other("disk full"),
                    file: tmp,
                })
            },
        )
        .expect_err("a non-denied error is final");
        assert_eq!(calls, 1);
        assert!(leftover_tmp(home.path()).is_empty());
    }

    /// #2828 cleanup question: a refused / stopped / finished pause must not
    /// delete a sentinel another `pause` wrote for a different run.
    #[test]
    fn cleanup_removes_only_the_sentinel_for_its_own_run() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        save_dev(h);
        let target = target_in(h);

        std::fs::write(&target, "run_id: r2\n").unwrap();
        remove_own_sentinel(h, "dev", "r1");
        assert!(target.exists(), "another run's sentinel must survive");

        remove_own_sentinel(h, "dev", "r2");
        assert!(!target.exists(), "its own sentinel is removed");

        remove_own_sentinel(h, "dev", "r2");
        assert!(!target.exists(), "an already-gone sentinel is fine");
    }
}
