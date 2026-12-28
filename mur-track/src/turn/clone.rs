//! How the project working tree is cloned into a turn track: plain copy
//! everywhere, APFS `clonefile(2)` on macOS.

use super::{SKIP_DIRS, copy_entry, skipped_cache_dir, tracked_dirs};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// How the project working tree is cloned into the track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeClone {
    /// Plain recursive copy. Always available; cost is linear in bytes.
    Copy,
    /// macOS APFS `clonefile(2)` per entry: metadata-only, blocks are shared
    /// until written. Requires track and project on one APFS volume —
    /// `.worktrees/` under the project guarantees that. Falls back to a byte
    /// copy per file when the kernel refuses (non-APFS volume, special file).
    #[cfg(target_os = "macos")]
    ApfsClone,
}

impl TreeClone {
    /// The best clone method for this host.
    pub fn detect() -> Self {
        #[cfg(target_os = "macos")]
        return TreeClone::ApfsClone;
        #[cfg(not(target_os = "macos"))]
        TreeClone::Copy
    }
}

/// Clone `src`'s working tree into `dst` (which already holds the `.git`
/// pointer), skipping [`SKIP_DIRS`] at every depth.
pub(super) fn clone_tree(src: &Path, dst: &Path, method: TreeClone) -> Result<()> {
    let tracked = tracked_dirs(src)?;
    walk_tree(src, Path::new(""), dst, &leaf_fn(method), &tracked)
}

/// How `method` copies one non-directory entry.
pub(super) fn leaf_fn(method: TreeClone) -> fn(&Path, &Path) -> Result<()> {
    match method {
        TreeClone::Copy => copy_entry,
        #[cfg(target_os = "macos")]
        TreeClone::ApfsClone => apfs::clone_entry,
    }
}

/// Recreate `src`'s directory structure under `dst`, calling `leaf` for every
/// non-directory entry and skipping [`SKIP_DIRS`] and `CACHEDIR.TAG`-tagged
/// directories at every depth. Directories are walked rather than cloned
/// whole so a nested `target/` is skipped too.
fn walk_tree(
    root: &Path,
    rel: &Path,
    dst: &Path,
    leaf: &dyn Fn(&Path, &Path) -> Result<()>,
    tracked: &HashSet<PathBuf>,
) -> Result<()> {
    let src = root.join(rel);
    for entry in std::fs::read_dir(&src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if SKIP_DIRS.iter().any(|s| name == *s) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if entry.file_type()?.is_dir() {
            let sub = rel.join(&name);
            if skipped_cache_dir(root, &sub, tracked) {
                continue;
            }
            std::fs::create_dir_all(&to)?;
            walk_tree(root, &sub, &to, leaf, tracked)?;
        } else {
            leaf(&from, &to)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod apfs {
    use super::copy_entry;
    use anyhow::Result;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// `CLONE_NOFOLLOW` from `<sys/clonefile.h>`; `libc` does not export it.
    const CLONE_NOFOLLOW: u32 = 0x0001;

    /// `clonefile(2)` one entry; a symlink is cloned as a symlink
    /// (`CLONE_NOFOLLOW`). Any refusal degrades to a byte copy of that one
    /// entry, so a stray non-APFS mount or special file never fails the turn.
    pub(super) fn clone_entry(from: &Path, to: &Path) -> Result<()> {
        if try_clonefile(from, to) {
            return Ok(());
        }
        copy_entry(from, to)
    }

    /// True when the kernel cloned `from` to `to`; false means the caller
    /// must copy bytes.
    pub(super) fn try_clonefile(from: &Path, to: &Path) -> bool {
        let (Ok(src), Ok(dst)) = (
            CString::new(from.as_os_str().as_bytes()),
            CString::new(to.as_os_str().as_bytes()),
        ) else {
            return false;
        };
        // SAFETY: both pointers are valid NUL-terminated paths for the call.
        unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), CLONE_NOFOLLOW) == 0 }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn clonefile_is_really_used_on_this_volume() {
            let td = tempfile::tempdir().unwrap();
            let from = td.path().join("a");
            std::fs::write(&from, "bytes").unwrap();
            assert!(
                super::try_clonefile(&from, &td.path().join("b")),
                "clonefile(2) refused on the temp volume — the fast path is dead here"
            );
            assert_eq!(
                std::fs::read_to_string(td.path().join("b")).unwrap(),
                "bytes"
            );
        }
    }
}
