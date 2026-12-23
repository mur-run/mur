//! running.lock file — flock-based stale detection + JSON persistence.

use fs2::FileExt;
use mur_common::LockFile;
use mur_common::lock_file::sentinel_path;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

/// Serialises [`update_own_lock`] with [`LockHandle::release`], so an update
/// that races shutdown cannot put the file back after it was removed.
static REWRITE: Mutex<()> = Mutex::new(());

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("lock already held")]
    AlreadyHeld,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug)]
pub struct LockHandle {
    /// Held open so the exclusive flock stays active for this process's
    /// lifetime.  This is the *sentinel* file, never renamed by `write_lock`,
    /// so the flock inode is always stable — see `is_stale` for why.
    sentinel: File,
    /// Path of the JSON data file (`running.lock`), removed on `release`.
    path: PathBuf,
}

impl LockHandle {
    pub fn acquire(path: &Path) -> Result<Self, LockError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let sentinel = sentinel_path(path);
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&sentinel)?;
        file.try_lock_exclusive()
            .map_err(|_| LockError::AlreadyHeld)?;
        // Record the holder pid in the sentinel, best-effort: failure to
        // write must not tear down the lock we just acquired.
        if file.set_len(0).is_ok() {
            let _ = file.write_all(std::process::id().to_string().as_bytes());
        }
        Ok(Self {
            sentinel: file,
            path: path.to_path_buf(),
        })
    }

    /// The sentinel's contents, read through the locked handle itself.
    fn held_sentinel_pid(&self) -> Option<String> {
        let mut file = &self.sentinel;
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut buf = String::new();
        file.read_to_string(&mut buf).ok()?;
        Some(buf)
    }

    pub fn release(self) {
        let _rewrite = REWRITE.lock().unwrap_or_else(PoisonError::into_inner);
        // Erase our pid from the sentinel while we still hold its flock, so a
        // later reader can't mistake a reused pid for this runtime. Only when
        // it still names us: without flock support a newer instance may have
        // written its own pid here, and that one must survive.
        // Read through the handle that holds the lock: on Windows the lock is
        // mandatory, so a fresh open of the sentinel can't read it (error 33)
        // and this erase would silently never happen.
        if self
            .held_sentinel_pid()
            .is_some_and(|s| s.trim() == std::process::id().to_string())
        {
            let _ = self.sentinel.set_len(0);
        }
        // Only remove the lock if we still own it: a stale duplicate instance
        // shutting down must not clobber the lock a newer instance has since
        // written (its release would leave the live agent looking stopped).
        if let Ok(lock) = read_lock(&self.path)
            && lock.pid != std::process::id()
        {
            return;
        }
        let _ = fs::remove_file(&self.path);
        // The sentinel stays. Unlinking it while we still hold the flock lets
        // a booting supervisor that already opened it win the flock on an
        // inode nobody else can see once we exit, while the next one creates
        // a fresh file and locks that too — two runtimes on one home (#790).
        // Its existence means nothing; only the flock does, and that goes
        // when this handle drops. Same rule as `mur-daemon/src/lock.rs`.
    }
}

pub fn write_lock(path: &Path, lock: &LockFile) -> Result<(), LockError> {
    replace_lock(path, lock, None)
}

/// Change this process's own lock after startup. The file keeps its mtime,
/// because readers take that as the time the sandbox sealed. Returns `false`,
/// writing nothing, when the lock is gone (released) or names another pid.
pub fn update_own_lock(path: &Path, change: impl FnOnce(&mut LockFile)) -> Result<bool, LockError> {
    let _rewrite = REWRITE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut lock = match read_lock(path) {
        Ok(lock) => lock,
        Err(LockError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if lock.pid != std::process::id() {
        return Ok(false);
    }
    let sealed_at = fs::metadata(path)?.modified()?;
    change(&mut lock);
    replace_lock(path, &lock, Some(sealed_at))?;
    Ok(true)
}

fn replace_lock(path: &Path, lock: &LockFile, mtime: Option<SystemTime>) -> Result<(), LockError> {
    let bytes = serde_json::to_vec_pretty(lock)?;
    let tmp = path.with_extension("lock.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&bytes)?;
        if let Some(t) = mtime {
            f.set_modified(t)?;
        }
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn read_lock(path: &Path) -> Result<LockFile, LockError> {
    let mut buf = String::new();
    File::open(path)?.read_to_string(&mut buf)?;
    Ok(serde_json::from_str(&buf)?)
}

/// A lock is stale if either
/// (a) its pid is not alive, or
/// (b) flock can be acquired (nobody's holding it).
///
/// Steps (a) uses `mur_common::lock_file::read` and `pid_alive` — the
/// canonical single source of truth (closes #36). Step (b) (flock probe) is
/// a stronger, runtime-specific check and stays local.
pub fn is_stale(path: &Path) -> Result<bool, LockError> {
    // Step (a): read + pid liveness via the canonical common helpers.
    let lock = match mur_common::lock_file::read(path).map_err(LockError::Io)? {
        None => return Ok(true), // no lock file → stale
        Some(l) => l,
    };
    if !mur_common::lock_file::pid_alive(lock.pid) {
        return Ok(true);
    }
    // Step (b): flock probe on the sentinel file (never renamed by write_lock,
    // so its inode is always the one held by a live LockHandle).  If this
    // process owns the lock, a fresh-fd flock returns a misleading result on
    // macOS/BSD (independent locks per open) — trust the pid in that case.
    if lock.pid == std::process::id() {
        return Ok(false);
    }
    let sentinel = sentinel_path(path);
    if !sentinel.exists() {
        // Sentinel absent means the lock was never cleanly acquired or was
        // already released; treat as stale.
        return Ok(true);
    }
    let file = OpenOptions::new().read(true).write(true).open(&sentinel)?;
    let can_acquire = file.try_lock_exclusive().is_ok();
    if can_acquire {
        let _ = FileExt::unlock(&file);
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_common::agent::LockTransports;

    fn lock_json(pid: u32) -> LockFile {
        LockFile {
            schema: 1,
            uuid: "u".into(),
            name: "t".into(),
            pid,
            ppid: 0,
            started_at: String::new(),
            binary_version: String::new(),
            transports: LockTransports {
                stdio: true,
                unix_socket: None,
                tcp: None,
                webhook: None,
            },
            card_digest: String::new(),
            capabilities: vec![],
            build_sha: String::new(),
            proto_version: 0,
            sandbox: None,
            startup_override: None,
            override_rejected: None,
        }
    }

    #[test]
    fn release_skips_when_lock_owned_by_other_pid() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("running.lock");
        let handle = LockHandle::acquire(&path).unwrap();
        // A newer instance has since written its own lock.
        write_lock(&path, &lock_json(std::process::id() + 1)).unwrap();
        handle.release();
        assert!(path.exists(), "release must not clobber another pid's lock");
        assert!(sentinel_path(&path).exists());
    }

    #[test]
    fn release_removes_own_lock() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("running.lock");
        let handle = LockHandle::acquire(&path).unwrap();
        write_lock(&path, &lock_json(std::process::id())).unwrap();
        handle.release();
        assert!(!path.exists());
        assert!(
            sentinel_path(&path).exists(),
            "the sentinel is never unlinked; only its flock carries ownership"
        );
    }

    #[test]
    fn update_changes_the_lock_but_not_its_mtime() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("running.lock");
        write_lock(&path, &lock_json(std::process::id())).unwrap();
        let sealed_at = SystemTime::now() - std::time::Duration::from_secs(600);
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.set_modified(sealed_at).unwrap();
        drop(f);
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(update_own_lock(&path, |l| l.name = "changed".into()).unwrap());
        assert_eq!(read_lock(&path).unwrap().name, "changed");
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
    }

    #[test]
    fn update_neither_recreates_a_released_lock_nor_touches_anothers() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("running.lock");
        let handle = LockHandle::acquire(&path).unwrap();
        write_lock(&path, &lock_json(std::process::id())).unwrap();
        handle.release();
        assert!(!update_own_lock(&path, |l| l.name = "changed".into()).unwrap());
        assert!(!path.exists());

        write_lock(&path, &lock_json(std::process::id() + 1)).unwrap();
        assert!(!update_own_lock(&path, |l| l.name = "changed".into()).unwrap());
        assert_eq!(read_lock(&path).unwrap().name, "t");
    }

    #[test]
    fn release_erases_own_pid_from_sentinel() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("running.lock");
        let handle = LockHandle::acquire(&path).unwrap();
        let sentinel = sentinel_path(&path);
        // Through the handle: Windows won't let a second open read a locked file.
        assert_eq!(
            handle.held_sentinel_pid().unwrap(),
            std::process::id().to_string()
        );
        handle.release();
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "");
    }

    #[test]
    fn release_keeps_a_sentinel_naming_another_pid() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("running.lock");
        let handle = LockHandle::acquire(&path).unwrap();
        // No-flock filesystem: a newer instance overwrote the sentinel pid.
        // Written through the held handle so this runs on Windows too, where
        // a second open of the locked sentinel can't write it.
        let other = (std::process::id() + 1).to_string();
        let mut file = &handle.sentinel;
        file.set_len(0).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(other.as_bytes()).unwrap();
        handle.release();
        assert_eq!(fs::read_to_string(sentinel_path(&path)).unwrap(), other);
    }
}
