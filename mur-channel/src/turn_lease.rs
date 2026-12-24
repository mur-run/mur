//! The live-turn lease of a channel conversation (#2564 review on #2570).
//!
//! An agent runtime answering a channel turn keeps that conversation's
//! history in `<agent_home>/conversations/channels/<id>.json` and writes it
//! when the turn ends. `mur channel delete` must not run under a live turn,
//! or that write lands after the delete and the history is back.
//!
//! Channel `state` cannot say whether a turn is running (every conversation
//! stays `working`), and elapsed time cannot either (a model call or a tool
//! can outlast any window). So the turn says it itself: from admission to
//! its last write it holds a *shared* advisory lock on
//! `<id>.turn` beside the history file. Delete takes the *exclusive* lock,
//! without waiting, on every agent's lease file and holds them all for the
//! whole delete, so:
//! - a turn already running makes delete refuse, however long it has been;
//! - a turn admitted during the delete waits, then finds the channel gone;
//! - a process that died released its lock with it — there is no stale
//!   marker to clean up and no pid to check.
//!
//! Lease files are empty and never unlinked by the runtime (unlinking a lock
//! file races a concurrent opener); delete removes them with the history.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use fs2::FileExt;

/// Under an agent's home: where its runtime keeps channel conversation
/// histories, and their lease files.
pub const AGENT_CHANNEL_HISTORY_DIR: [&str; 2] = ["conversations", "channels"];
/// Extension of a conversation's lease file, beside its `.json` history.
const LEASE_EXT: &str = "turn";
/// Retries for a probe refused with `PermissionDenied`. Only Windows says that
/// about a file that is on its way out; elsewhere it is a real refusal.
const PROBE_RETRIES: u32 = if cfg!(windows) { 10 } else { 0 };
const PROBE_RETRY_STEP: Duration = Duration::from_millis(5);

/// `<agent_home>/conversations/channels`.
pub fn agent_history_dir(agent_home: &Path) -> PathBuf {
    AGENT_CHANNEL_HISTORY_DIR
        .iter()
        .fold(agent_home.to_path_buf(), |p, c| p.join(c))
}

/// `<dir>/<channel_id>.turn`. Refuses an id that is not one safe component.
pub fn lease_path(dir: &Path, channel_id: &str) -> Result<PathBuf> {
    crate::id::check_channel_id(channel_id)?;
    Ok(dir.join(format!("{channel_id}.{LEASE_EXT}")))
}

fn open(dir: &Path, channel_id: &str) -> Result<File> {
    let path = lease_path(dir, channel_id)?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open turn lease {}", path.display()))
}

/// Held by a running turn; dropping it ends the lease.
#[derive(Debug)]
pub struct TurnLease {
    lock: File,
}

impl Drop for TurnLease {
    /// Unlock explicitly instead of relying on the close (#2755). An flock
    /// belongs to the open file description, and a child forked by another
    /// thread holds a duplicate of it until it execs, so the close alone can
    /// leave the lease held past the turn. Unlocking releases it for every
    /// duplicate. A failed unlock is not reported: the close that follows
    /// still releases it once no duplicate is left.
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.lock);
    }
}

/// Take `channel_id`'s lease for one turn, waiting while a delete holds it.
/// Blocking: call off the async workers.
pub fn begin_turn(dir: &Path, channel_id: &str) -> Result<TurnLease> {
    let f = open(dir, channel_id)?;
    FileExt::lock_shared(&f).context("lock turn lease (shared)")?;
    Ok(TurnLease { lock: f })
}

/// Held by a delete; while it lives no turn can be admitted.
#[derive(Debug)]
pub struct DeleteLease {
    lock: File,
}

impl Drop for DeleteLease {
    /// Same as [`TurnLease`]'s: an inherited duplicate must not keep turns
    /// waiting after the delete is done.
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.lock);
    }
}

/// The exclusive lease, or `None` when a turn holds it right now. Never
/// waits.
pub fn try_exclusive(dir: &Path, channel_id: &str) -> Result<Option<DeleteLease>> {
    lock_exclusive_now(open(dir, channel_id)?)
}

fn lock_exclusive_now(f: File) -> Result<Option<DeleteLease>> {
    match FileExt::try_lock_exclusive(&f) {
        Ok(()) => Ok(Some(DeleteLease { lock: f })),
        Err(e) if e.kind() == fs2::lock_contended_error().kind() => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context("lock turn lease (exclusive)")),
    }
}

/// Whether a turn is running in `channel_id` right now. Never waits and never
/// creates a lease file: no file means no turn ever ran there. The probe holds
/// the exclusive lock for an instant, so a turn starting in that moment waits
/// for it, and a delete may refuse once and can be run again. For the same
/// reason `true` can be wrong for an instant: another probe or a delete holds
/// the lock just like a turn does. Good enough for a notice, not for a decision.
pub fn turn_running(dir: &Path, channel_id: &str) -> Result<bool> {
    let path = lease_path(dir, channel_id)?;
    // Not `open`: a delete can remove the file at any moment, and creating it
    // again would leave a stray one behind.
    let opened = open_if_present(
        || OpenOptions::new().write(true).open(&path),
        PROBE_RETRIES,
        std::thread::sleep,
    )
    .with_context(|| format!("open turn lease {}", path.display()))?;
    match opened {
        Some(f) => Ok(lock_exclusive_now(f)?.is_none()),
        None => Ok(false),
    }
}

/// Run `open`; `None` when the file is not there. While Windows is deleting a
/// file, opening it fails with `ERROR_ACCESS_DENIED` instead of "not found",
/// so that is tried again up to `retries` times: the file is then gone, or the
/// refusal is real and is returned. `sleep` is injected so tests need not wait.
fn open_if_present<T>(
    mut open: impl FnMut() -> std::io::Result<T>,
    retries: u32,
    mut sleep: impl FnMut(Duration),
) -> std::io::Result<Option<T>> {
    use std::io::ErrorKind;
    let mut attempt = 0;
    loop {
        match open() {
            Ok(f) => return Ok(Some(f)),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) if e.kind() == ErrorKind::PermissionDenied && attempt < retries => {
                attempt += 1;
                sleep(PROBE_RETRY_STEP * attempt);
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01a21066-f6f3-7213-bbae-f7a3eaeeb0f8";

    #[test]
    fn a_running_turn_blocks_the_exclusive_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let turn = begin_turn(tmp.path(), ID).unwrap();
        assert!(try_exclusive(tmp.path(), ID).unwrap().is_none());
        drop(turn);
        assert!(try_exclusive(tmp.path(), ID).unwrap().is_some());
    }

    /// #2755: a duplicate of the lease fd (what a child forked mid-turn
    /// inherits until it execs) must not outlive the turn's lease.
    #[test]
    fn an_inherited_duplicate_does_not_keep_the_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let turn = begin_turn(tmp.path(), ID).unwrap();
        let dup = turn.lock.try_clone().unwrap();
        drop(turn);
        assert!(try_exclusive(tmp.path(), ID).unwrap().is_some());
        drop(dup);
    }

    /// Same as above for a delete: an inherited duplicate of its fd must not
    /// keep the next delete (or a turn) out once the delete is done.
    #[test]
    fn an_inherited_duplicate_does_not_keep_the_delete_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let del = try_exclusive(tmp.path(), ID).unwrap().unwrap();
        let dup = del.lock.try_clone().unwrap();
        drop(del);
        assert!(try_exclusive(tmp.path(), ID).unwrap().is_some());
        drop(dup);
    }

    #[test]
    fn turns_of_several_agents_share_it() {
        let tmp = tempfile::tempdir().unwrap();
        let _a = begin_turn(tmp.path(), ID).unwrap();
        let _b = begin_turn(tmp.path(), ID).unwrap();
        assert!(try_exclusive(tmp.path(), ID).unwrap().is_none());
    }

    #[test]
    fn a_turn_waits_for_a_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let del = try_exclusive(tmp.path(), ID).unwrap().unwrap();
        let dir = tmp.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let _l = begin_turn(&dir, ID).unwrap();
            tx.send(()).unwrap();
        });
        let waited = rx.recv_timeout(std::time::Duration::from_millis(200));
        assert!(waited.is_err(), "turn admitted while delete held the lease");
        drop(del);
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        t.join().unwrap();
    }

    #[test]
    fn turn_running_follows_the_lease_and_leaves_no_file() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!turn_running(tmp.path(), ID).unwrap());
        assert!(!lease_path(tmp.path(), ID).unwrap().exists());
        let turn = begin_turn(tmp.path(), ID).unwrap();
        assert!(turn_running(tmp.path(), ID).unwrap());
        drop(turn);
        assert!(!turn_running(tmp.path(), ID).unwrap());
    }

    /// The file can go (a channel delete) at any point of the probe.
    #[test]
    fn turn_running_never_recreates_a_deleted_lease_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = lease_path(tmp.path(), ID).unwrap();
        for _ in 0..500 {
            std::fs::write(&path, "").unwrap();
            std::thread::scope(|s| {
                s.spawn(|| turn_running(tmp.path(), ID).unwrap());
                std::fs::remove_file(&path).unwrap();
            });
            assert!(!path.exists());
        }
    }

    /// What Windows answers while the file is being deleted: denied, then gone.
    #[test]
    fn a_file_being_deleted_counts_as_gone() {
        use std::io::{Error, ErrorKind};
        let mut calls = 0;
        let mut sleeps = Vec::new();
        let out = open_if_present(
            || -> std::io::Result<()> {
                calls += 1;
                Err(Error::from(if calls < 3 {
                    ErrorKind::PermissionDenied
                } else {
                    ErrorKind::NotFound
                }))
            },
            5,
            |d| sleeps.push(d),
        );
        assert!(out.unwrap().is_none());
        assert_eq!(calls, 3);
        assert_eq!(sleeps.len(), 2);
    }

    #[test]
    fn a_lasting_refusal_is_still_an_error() {
        use std::io::{Error, ErrorKind};
        let mut calls = 0;
        let err = open_if_present(
            || -> std::io::Result<()> {
                calls += 1;
                Err(Error::from(ErrorKind::PermissionDenied))
            },
            5,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(calls, 6, "the first try and five retries");
    }

    #[test]
    fn an_unsafe_id_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(begin_turn(tmp.path(), "../x").is_err());
    }
}
