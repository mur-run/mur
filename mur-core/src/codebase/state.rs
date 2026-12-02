//! Persistent index state: metadata (`*.meta.json`), live progress
//! (`*.progress.json`) and the single-writer lock (`*.lock`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{CodebaseIndex, FileMeta};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct IndexMetadata {
    #[serde(default)]
    pub project_path: String,
    /// Main repo root (== project_path for the primary worktree). Recorded so the
    /// orphan sweep can tell "linked worktree removed" (repo present, worktree gone
    /// → prune) from "drive unmounted / repo deleted" (repo gone → keep). Empty on
    /// legacy metadata, which is therefore never auto-pruned.
    #[serde(default)]
    pub repo_root: String,
    /// Vector width the index was built at. `None` on legacy metadata (built
    /// before dims were recorded) — stamped on the next save without forcing
    /// a rebuild. ponytail: legacy None can't detect an old-dims table; a
    /// lance schema probe would close that, add it if users hit it.
    #[serde(default)]
    pub dimensions: Option<usize>,
    /// Commit HEAD pointed at when this index was built, read *before* the
    /// scan and stamped only on success — so a commit landing mid-scan leaves
    /// the index stale and it is rebuilt on the next pass. `None` on legacy
    /// metadata and for projects that are not git repositories.
    #[serde(default)]
    pub indexed_head: Option<String>,
    pub files: HashMap<String, FileMeta>,
    pub last_indexed: String,
}

/// Written during background indexing so `mur project status` can show live progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexProgress {
    pub status: IndexStatus,
    pub total_chunks: usize,
    pub done_chunks: usize,
    pub errors: usize,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum IndexStatus {
    Running,
    Done,
    Error,
}

/// An I/O failure on one of the index's own state files, with the path it hit.
/// `op` keeps the historical wording ("writing index lock <path>").
#[derive(Debug, thiserror::Error)]
#[error("{op} {}", path.display())]
pub struct IndexStateIoError {
    pub op: &'static str,
    pub path: PathBuf,
    #[source]
    pub source: std::io::Error,
}

impl IndexStateIoError {
    pub(crate) fn new(op: &'static str, path: &Path, source: std::io::Error) -> Self {
        Self {
            op,
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Lightweight lock file to prevent concurrent indexing of the same project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexLock {
    pub pid: u32,
    pub project_name: String,
    pub started_at: String,
}

impl CodebaseIndex {
    pub(super) fn meta_path(&self) -> PathBuf {
        self.lance_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{}.meta.json", self.project_name))
    }

    pub(super) fn load_meta(&self) -> Option<IndexMetadata> {
        self.read_meta().ok()
    }

    /// `load_meta` with the reason kept: an I/O failure carries its
    /// `ErrorKind` and raw OS code, a parse failure its serde message. Lets a
    /// test report *why* a read failed instead of a bare `None` (#2481).
    pub(super) fn read_meta(&self) -> Result<IndexMetadata, String> {
        let data = read_meta_file(&self.meta_path()).map_err(|e| {
            format!(
                "read failed: kind={:?} os_error={:?}: {e}",
                e.kind(),
                e.raw_os_error()
            )
        })?;
        serde_json::from_str(&data).map_err(|e| format!("parse failed: {e}"))
    }

    /// Vector width recorded at build time (`None` for legacy indexes). Used
    /// by `mur project status` to flag stale-dims indexes (#757).
    pub fn recorded_dimensions(&self) -> Option<usize> {
        self.load_meta()?.dimensions
    }

    /// Atomically replace the metadata: write a sibling `.tmp-<pid>` file in
    /// the same directory, then `rename` it over the target. A reader (or a
    /// crash mid-write) therefore only ever sees the old or the new document,
    /// never a torn one.
    pub(super) fn save_meta(&self, meta: &IndexMetadata) -> Result<()> {
        let path = self.meta_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string_pretty(meta)?;
        let mut tmp = path.clone().into_os_string();
        tmp.push(format!(".tmp-{}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, data)
            .with_context(|| format!("writing index meta temp {}", tmp.display()))?;
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(
                anyhow::Error::new(e).context(format!("replacing index meta {}", path.display()))
            );
        }
        Ok(())
    }

    pub(crate) fn lock_path(&self) -> PathBuf {
        self.lance_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{}.lock", self.project_name))
    }

    pub(super) fn progress_path(&self) -> PathBuf {
        self.lance_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{}.progress.json", self.project_name))
    }

    /// Try to acquire the index lock. Returns Ok(true) if we got it, Ok(false) if another
    /// live process holds it, Err if I/O fails.
    ///
    /// Write failures carry an [`IndexStateIoError`] naming the path, so a
    /// caller can tell a denied index dir apart from any other failure without
    /// matching message text.
    pub fn try_acquire_lock(&self) -> Result<bool> {
        let path = self.lock_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| IndexStateIoError::new("creating index dir", parent, e))?;
        }
        // Check existing lock
        if path.exists()
            && let Ok(data) = std::fs::read_to_string(&path)
            && let Ok(lock) = serde_json::from_str::<IndexLock>(&data)
            && mur_common::lock_file::pid_alive(lock.pid)
        {
            return Ok(false); // Another live process holds the lock
            // Stale lock — pid is dead, we'll overwrite
        }
        let lock = IndexLock {
            pid: std::process::id(),
            project_name: self.project_name.clone(),
            started_at: chrono::Utc::now().to_rfc3339(),
        };
        std::fs::write(&path, serde_json::to_string(&lock)?)
            .map_err(|e| IndexStateIoError::new("writing index lock", &path, e))?;
        Ok(true)
    }

    /// Hand a lock this process just acquired over to the worker it spawned,
    /// so a crashed worker reads as a dead holder instead of blocking the
    /// project for as long as the spawner lives.
    pub fn hand_lock_to(&self, pid: u32) -> Result<()> {
        let lock = IndexLock {
            pid,
            project_name: self.project_name.clone(),
            started_at: chrono::Utc::now().to_rfc3339(),
        };
        let path = self.lock_path();
        std::fs::write(&path, serde_json::to_string(&lock)?)
            .map_err(|e| IndexStateIoError::new("writing index lock", &path, e))?;
        Ok(())
    }

    /// Remove the lock only if it still names `pid`. A lock taken over by
    /// someone else since then is left alone. The index worker releases its
    /// own lock this way; the spawner that handed it over does the same for
    /// a worker that died without getting there.
    pub fn release_lock_if_held_by(&self, pid: u32) {
        let path = self.lock_path();
        let held = std::fs::read_to_string(&path)
            .ok()
            .and_then(|d| serde_json::from_str::<IndexLock>(&d).ok())
            .is_some_and(|l| l.pid == pid);
        if held {
            let _ = std::fs::remove_file(&path);
        }
    }

    /// Write progress for `mur project status` to read.
    pub fn write_progress(&self, progress: &IndexProgress) -> Result<()> {
        let path = self.progress_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, serde_json::to_string(progress)?)?;
        Ok(())
    }

    /// Read progress file if it exists.
    pub fn read_progress(&self) -> Option<IndexProgress> {
        let path = self.progress_path();
        let data = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&data).ok()
    }
}

#[cfg(test)]
#[path = "state_tests.rs"]
mod tests;

/// Wall-clock budget a meta read may spend retrying transient Windows read
/// errors. A deadline, not a retry count: CI measured a count of 20 x 5 ms
/// sleeps waiting ~160-195 ms on Windows, not the nominal 100 ms (#2693) —
/// presumably sleeps rounding up to the scheduler tick. A deadline holds
/// whatever the sleep granularity.
#[cfg(windows)]
const META_READ_BUDGET: std::time::Duration = std::time::Duration::from_millis(100);
/// Pause between those retries, clipped to whatever is left of the budget.
#[cfg(windows)]
const META_READ_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(5);
/// `ERROR_SHARING_VIOLATION`: another handle (an antivirus scan, the indexer)
/// holds the file without the share mode we need.
#[cfg(windows)]
const ERROR_SHARING_VIOLATION: i32 = 32;
/// `ERROR_LOCK_VIOLATION`: a byte-range lock on the file is held elsewhere.
#[cfg(windows)]
const ERROR_LOCK_VIOLATION: i32 = 33;

/// Whether a failed meta read is a transient Windows contention error worth
/// retrying. `PermissionDenied` covers `ERROR_ACCESS_DENIED` (the old file is
/// delete-pending while `save_meta`'s `rename` replaces it). std maps sharing
/// and lock violations to `Uncategorized`, so those are matched by raw code —
/// without that they skipped the retry entirely (#2481).
///
/// `NotFound` is retried too: CI observed a reader getting
/// `ERROR_FILE_NOT_FOUND` while the file was being replaced (#2481, seen on
/// `main` after #2635). The mechanism is inferred, not verified — presumably
/// the name briefly resolves to nothing during the replace. The cost is
/// deliberate and bounded: a meta file that is really absent (the first index
/// of a project) waits out the whole retry budget, `META_READ_BUDGET` (plus at
/// most one oversleep of the final pause), once, on Windows only.
#[cfg(windows)]
fn is_transient_read_error(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
    ) || matches!(
        e.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

/// Read the meta file. On Windows, opening a file at the instant `save_meta`'s
/// `rename` replaces it, or while another process briefly holds it, fails
/// transiently, so those errors are retried before giving up; the next
/// attempt sees the complete new document.
#[cfg(windows)]
fn read_meta_file(path: &Path) -> std::io::Result<String> {
    retry_within(
        META_READ_BUDGET,
        META_READ_RETRY_DELAY,
        || std::fs::read_to_string(path),
        is_transient_read_error,
    )
}

/// Read the meta file. Elsewhere `rename` replaces it atomically, so a single
/// read is enough.
#[cfg(not(windows))]
fn read_meta_file(path: &Path) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}

/// Run `op` until it succeeds, fails with an error `transient` rejects, or
/// `budget` of wall-clock time has passed — then return the last result.
/// Each pause is clipped to the time left, so the time spent sleeping is the
/// budget plus at most one oversleep of the final pause, however coarse the
/// platform's sleep granularity. The budget is soft: a final `op` still runs
/// after the last pause, and an `op` already in flight is never cut short, so
/// the call as a whole can outlast the budget by that much. `op` always runs
/// at least once.
///
/// Platform-neutral so the deadline is tested on every OS, not only Windows.
#[cfg(any(windows, test))]
fn retry_within<T>(
    budget: std::time::Duration,
    pause: std::time::Duration,
    mut op: impl FnMut() -> std::io::Result<T>,
    transient: impl Fn(&std::io::Error) -> bool,
) -> std::io::Result<T> {
    let deadline = std::time::Instant::now() + budget;
    loop {
        match op() {
            Err(e) if transient(&e) => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(e);
                }
                std::thread::sleep(pause.min(left));
            }
            other => return other,
        }
    }
}
