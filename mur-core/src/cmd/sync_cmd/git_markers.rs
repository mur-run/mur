//! Keeps the workflow markers and the lock file out of git sync.
//!
//! They say what this one device last synced with the server. On another
//! device they would describe a sync that never happened there.

use super::transport::run_git_in;
use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Relative to `~/.mur`, which is the root of the repository.
const DEVICE_ONLY: [&str; 4] = [
    "workflows/*.synced",
    "workflows/*.synced-base",
    "workflows/*.synced-sent",
    "workflows/.sync.lock",
];

/// Where git keeps `name`, which is not under `.git` in a linked worktree.
pub(super) fn git_path(mur_dir: &Path, name: &str) -> Result<PathBuf> {
    let path = run_git_in(mur_dir, &["rev-parse", "--git-path", name])?;
    Ok(mur_dir.join(path.trim_end_matches(['\r', '\n'])))
}

/// Add the files to this repository's own exclude file. Not to `.gitignore`:
/// that belongs to the user, and changing it before a pull can stop the pull.
pub(super) fn ignore(mur_dir: &Path) -> Result<()> {
    let path = git_path(mur_dir, "info/exclude")?;
    let mut body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let before = body.len();
    for pattern in DEVICE_ONLY {
        let rule = format!("/{pattern}");
        if body.lines().any(|line| line.trim() == rule) {
            continue;
        }
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&rule);
        body.push('\n');
    }
    if body.len() == before {
        return Ok(());
    }
    replace(&path, &body).with_context(|| format!("write {}", path.display()))
}

/// Replace the file in one step, so an interrupted write cannot lose the
/// user's own rules. A symlink to an existing file stays, and its target is
/// replaced.
fn replace(path: &Path, body: &str) -> Result<()> {
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e.into()),
    };
    let dir = target.parent().context("no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(body.as_bytes())?;
    if let Ok(meta) = std::fs::metadata(&target) {
        tmp.as_file().set_permissions(meta.permissions())?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(&target)?;
    Ok(())
}

/// Stage the removal of files that an earlier MUR committed; an ignore rule
/// does not apply to those. The files on this device stay. Belongs right
/// before the commit, because a pull refuses to run with staged changes.
///
/// Another device loses its copies when it pulls the removal. Its next cloud
/// sync then treats the workflows as never synced, and saves a local version
/// that differs from the server's before replacing it.
pub(super) fn untrack(mur_dir: &Path) -> Result<()> {
    let specs = DEVICE_ONLY.map(|pattern| format!(":(glob){pattern}"));
    let mut args = vec!["rm", "--cached", "-f", "-q", "--ignore-unmatch", "--"];
    args.extend(specs.iter().map(String::as_str));
    run_git_in(mur_dir, &args).map(|_| ())
}
