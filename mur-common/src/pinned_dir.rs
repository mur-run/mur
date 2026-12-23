//! A directory in an agent-writable tree, pinned once and then used only through that handle.
//!
//! The directory sits in a tree the agent can write. Checking the path and
//! then reading or deleting by path again leaves a window in which the agent
//! swaps the directory for a symlink, and `O_NOFOLLOW` on the final file only
//! guards the last component, not its parent. So on Unix the directory is
//! opened once with `O_DIRECTORY | O_NOFOLLOW` and every listing, open and
//! unlink after that is relative to the descriptor: a later swap of the path
//! changes nothing we touch. Windows does the same with a directory handle and
//! NT handle-relative opens; see `pinned_dir_windows.rs`.
//!
//! Entries are opened `O_NONBLOCK`: opening a FIFO with no writer would
//! otherwise block before its type could be checked, and a planted FIFO would
//! hang every client that lists requests.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
pub struct PinnedDir {
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl PinnedDir {
    /// Open `dir` itself without following a symlink at it.
    pub fn open(dir: &Path) -> io::Result<Self> {
        use rustix::fs::{CWD, Mode, OFlags, openat};
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = openat(CWD, dir, flags, Mode::empty())?;
        Ok(Self { fd })
    }

    /// Entry names that are valid UTF-8; anything else cannot be an id.
    pub fn names(&self) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        self.walk(|name, _| {
            out.push(name.to_owned());
            Ok(())
        })?;
        Ok(out)
    }

    /// Hand each of [`names`](Self::names) to `f` without collecting them, for
    /// a directory whose owner decides how many entries it holds. The flag says
    /// whether the entry was a regular file when it was listed.
    pub fn for_each_entry(&self, mut f: impl FnMut(&str, bool)) -> io::Result<()> {
        use rustix::fs::{AtFlags, FileType, statat};
        self.walk(|name, listed| {
            let kind = match listed {
                // Some filesystems do not say; ask about the entry itself.
                FileType::Unknown => match statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(st) => FileType::from_raw_mode(st.st_mode),
                    Err(rustix::io::Errno::NOENT) => return Ok(()),
                    Err(e) => return Err(e.into()),
                },
                known => known,
            };
            f(name, kind == FileType::RegularFile);
            Ok(())
        })
    }

    /// The listing itself, with the type it gives for each entry. Asks nothing
    /// about the entries, so it needs no more than a readable directory.
    fn walk(
        &self,
        mut f: impl FnMut(&str, rustix::fs::FileType) -> io::Result<()>,
    ) -> io::Result<()> {
        for entry in rustix::fs::Dir::read_from(&self.fd)? {
            let entry = entry?;
            if let Ok(name) = entry.file_name().to_str()
                && !matches!(name, "." | "..")
            {
                f(name, entry.file_type())?;
            }
        }
        Ok(())
    }

    /// The entry `name` if it is a regular file; `None` for anything else
    /// (a link, a FIFO, a device, a directory). Never blocks on a FIFO.
    pub fn open_regular(&self, name: &str) -> io::Result<Option<File>> {
        use rustix::fs::{FileType, Mode, OFlags, fstat, openat};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = openat(&self.fd, name, flags, Mode::empty())?;
        if FileType::from_raw_mode(fstat(&fd)?.st_mode) != FileType::RegularFile {
            return Ok(None);
        }
        Ok(Some(File::from(fd)))
    }

    /// Unlink the entry `name` itself, inside the pinned directory.
    pub fn unlink(&self, name: &str) -> io::Result<()> {
        rustix::fs::unlinkat(&self.fd, name, rustix::fs::AtFlags::empty())?;
        Ok(())
    }

    /// Create `name` fresh (`O_EXCL`, owner-only) inside the pinned
    /// directory. Fails if anything — a file, a planted link — is there.
    pub fn create_new(&self, name: &str) -> io::Result<File> {
        use rustix::fs::{Mode, OFlags, openat};
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = openat(&self.fd, name, flags, Mode::from_raw_mode(0o600))?;
        Ok(File::from(fd))
    }

    /// Rename `from` to `to`, both inside the pinned directory. A link at
    /// `to` is replaced itself, never written through.
    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        rustix::fs::renameat(&self.fd, from, &self.fd, to)?;
        Ok(())
    }
}

#[cfg(windows)]
#[path = "pinned_dir_windows.rs"]
mod windows;
#[cfg(windows)]
pub use windows::PinnedDir;

#[cfg(test)]
#[path = "pinned_dir_tests.rs"]
mod tests;

#[cfg(all(test, windows))]
#[path = "pinned_dir_windows_tests.rs"]
mod windows_tests;
