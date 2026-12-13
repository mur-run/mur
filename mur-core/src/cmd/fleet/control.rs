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

/// Stop or pause, as one signal a DAG run polls. Stop is checked first, so a
/// run with both sentinels set halts as `Stop` (design §6).
pub fn halt_signal(mur_home: &Path, name: &str, run_id: &str) -> crate::executor::dag::HaltSignal {
    use crate::executor::dag::HaltReason;
    let (home, name, run_id) = (mur_home.to_path_buf(), name.to_string(), run_id.to_string());
    std::sync::Arc::new(move || {
        if is_stopped(&home, &name) {
            Some(HaltReason::Stop)
        } else if is_paused(&home, &name, &run_id) {
            Some(HaltReason::Pause)
        } else {
            None
        }
    })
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

    #[test]
    fn halt_signal_fires_on_either_sentinel_and_reports_stop_over_pause() {
        use crate::executor::dag::HaltReason;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        save_dev(home);
        let sig = halt_signal(home, "dev", "r1");
        assert_eq!(sig(), None);
        write_pause(home, "r1");
        assert_eq!(sig(), Some(HaltReason::Pause));
        // Both set: stop is reported, never pause.
        cmd_fleet_stop(home, "dev").unwrap();
        assert_eq!(sig(), Some(HaltReason::Stop));
        // Negative control: a pause for another run does not fire.
        cmd_fleet_start(home, "dev").unwrap();
        assert_eq!(halt_signal(home, "dev", "r2")(), None);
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
}
