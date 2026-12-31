//! Keeps the workflow markers and the lock file out of git sync.
//!
//! They say what this one device last synced with the server. On another
//! device they would describe a sync that never happened there.

use super::transport::run_git_in;
use anyhow::{Context, Result};
use std::path::Path;

/// Relative to `~/.mur`, which is the root of the repository.
const DEVICE_ONLY: [&str; 4] = [
    "workflows/*.synced",
    "workflows/*.synced-base",
    "workflows/*.synced-sent",
    "workflows/.sync.lock",
];

/// Add the files to this repository's own exclude file. Not to `.gitignore`:
/// that belongs to the user, and changing it before a pull can stop the pull.
pub(super) fn ignore(mur_dir: &Path) -> Result<()> {
    let path = run_git_in(mur_dir, &["rev-parse", "--git-path", "info/exclude"])?;
    let path = mur_dir.join(path.trim_end_matches(['\r', '\n']));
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
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))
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
