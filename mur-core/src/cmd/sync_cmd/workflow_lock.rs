//! One workflow sync at a time on this device.
//!
//! A pull decides from the server's list, the local file and its markers, and
//! a push from the file and its markers. Another `mur` process that changes
//! any of them in between could make a pull put an older version back, or a
//! push replace one nobody here has seen. So a pull holds this lock from
//! before it reads the list until the last marker is written, and a push from
//! before it reads the first marker until then.
//!
//! The lock file is next to the markers, so whoever can write those can lock.
//! It is never removed; the lock ends with the guard or the process. Git must
//! not track it (`git_markers`): a pull could then delete it while it is
//! locked, and the next process would lock a new file. An older MUR does not
//! take it.
//!
//! Not reentrant: a holder that acquires it again waits for itself.

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;

/// Short, because `mur context` and the end of a session wait for it too.
/// Skipping is harmless: the next sync does the work.
const WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);

pub(super) fn lock_path(workflows_dir: &Path) -> PathBuf {
    workflows_dir.join(".sync.lock")
}

#[derive(Debug)]
pub(super) struct WorkflowLock {
    _file: File,
}

impl WorkflowLock {
    /// `workflows_dir` must exist.
    pub async fn acquire(workflows_dir: &Path) -> Result<Self> {
        let path = lock_path(workflows_dir);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        let deadline = Instant::now() + WAIT;
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(e) if e.kind() == fs2::lock_contended_error().kind() => {}
                Err(e) => return Err(e).with_context(|| format!("lock {}", path.display())),
            }
            if Instant::now() >= deadline {
                bail!("another `mur` process is syncing workflows; run `mur sync` again later");
            }
            tokio::time::sleep(POLL).await;
        }
    }
}
