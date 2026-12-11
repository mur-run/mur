//! Filesystem seam for bundle install. Only `symlink_metadata` is used to
//! inspect paths (spec §5 Path safety); no method follows a symlink except
//! `rename`, which replaces the link at the destination.

use super::TEMP_TAG;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Mode for `is_exec` entries on unix (spec §5 step 4).
pub(crate) const EXEC_MODE: u32 = 0o755;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    File,
    Symlink,
    Dir,
    Other,
}

/// Outcome of `write_new`. Only `Write` means MUR created the file, so only
/// then may the caller remove it.
#[derive(Debug)]
pub(crate) enum CreateErr {
    /// Something (file, dir, or symlink) already sits at the path; nothing created.
    Exists,
    /// Creation failed for another reason; nothing created.
    Create(io::Error),
    /// MUR created the file but writing its bytes failed.
    Write(io::Error),
}

pub(crate) trait BundleFs {
    fn lstat(&self, p: &Path) -> io::Result<FileKind>;
    fn create_dir(&self, p: &Path) -> io::Result<()>;
    /// `create_new` (`O_EXCL`): never follows or replaces anything at `p`.
    fn write_new(&self, p: &Path, bytes: &[u8]) -> Result<(), CreateErr>;
    /// chmod `EXEC_MODE` on unix; no-op elsewhere.
    fn set_exec(&self, p: &Path) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, p: &Path) -> io::Result<()>;
    fn remove_dir(&self, p: &Path) -> io::Result<()>;
    fn read(&self, p: &Path) -> io::Result<Vec<u8>>;
    /// Open (create if missing, never truncate) the lock file.
    fn open_lock_file(&self, p: &Path) -> io::Result<std::fs::File>;
}

pub(crate) struct RealFs;

impl BundleFs for RealFs {
    fn lstat(&self, p: &Path) -> io::Result<FileKind> {
        let t = std::fs::symlink_metadata(p)?.file_type();
        Ok(if t.is_symlink() {
            FileKind::Symlink
        } else if t.is_dir() {
            FileKind::Dir
        } else if t.is_file() {
            FileKind::File
        } else {
            FileKind::Other
        })
    }
    fn create_dir(&self, p: &Path) -> io::Result<()> {
        std::fs::create_dir(p)
    }
    fn write_new(&self, p: &Path, bytes: &[u8]) -> Result<(), CreateErr> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(p)
            .map_err(|e| match e.kind() {
                io::ErrorKind::AlreadyExists => CreateErr::Exists,
                _ => CreateErr::Create(e),
            })?;
        f.write_all(bytes).map_err(CreateErr::Write)
    }
    fn set_exec(&self, p: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(EXEC_MODE))
        }
        #[cfg(not(unix))]
        {
            let _ = p;
            Ok(())
        }
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        std::fs::remove_file(p)
    }
    fn remove_dir(&self, p: &Path) -> io::Result<()> {
        std::fs::remove_dir(p)
    }
    fn read(&self, p: &Path) -> io::Result<Vec<u8>> {
        std::fs::read(p)
    }
    fn open_lock_file(&self, p: &Path) -> io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(p)
    }
}

/// Source of temp-name suffixes; a test seam so a test can plant something
/// at the exact name the next attempt will use (spec §8 temp-file safety).
pub(crate) trait TempNamer {
    fn suffix(&self) -> String;
}

/// `<pid>-<n>` with `n` from a process-wide counter (spec §5 step 4).
pub(crate) struct ProcessTempNamer;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TempNamer for ProcessTempNamer {
    fn suffix(&self) -> String {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{}-{n}", std::process::id())
    }
}

/// Hidden temp name next to `file_name`: `.<file_name>.mur-tmp-<suffix>`.
pub(crate) fn temp_name(file_name: &str, suffix: &str) -> String {
    format!(".{file_name}{TEMP_TAG}{suffix}")
}
