//! Project-relative paths whose parents may have stopped being directories.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The topmost parent of `rel` under `root` that exists and is not a real
/// directory: a symlink or a file. Nothing below it belongs to the tree at
/// `root`, and following a symlink there can leave the project, so callers
/// treat `rel` as absent.
pub(crate) fn blocking_parent(root: &Path, rel: &Path) -> Option<PathBuf> {
    let mut parents: Vec<&Path> = rel
        .ancestors()
        .skip(1)
        .filter(|a| !a.as_os_str().is_empty())
        .collect();
    parents.reverse();
    for parent in parents {
        match std::fs::symlink_metadata(root.join(parent)) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Some(parent.to_path_buf()),
            Err(_) => return None,
        }
    }
    None
}

/// A directory itself, not a symlink to one.
pub(crate) fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

pub(crate) fn read_dir(dir: &Path) -> Result<Vec<PathBuf>> {
    std::fs::read_dir(dir)
        .and_then(|rd| rd.map(|e| e.map(|e| e.path())).collect())
        .with_context(|| format!("read {}", dir.display()))
}

/// Everything under the directory `rel` that is not itself a directory,
/// relative to `root`. Symlinks are listed, not followed.
pub(crate) fn files_below(root: &Path, rel: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.join(rel)];
    while let Some(dir) = stack.pop() {
        for child in read_dir(&dir)? {
            if is_real_dir(&child) {
                stack.push(child);
            } else {
                out.push(child.strip_prefix(root)?.to_path_buf());
            }
        }
    }
    Ok(out)
}
