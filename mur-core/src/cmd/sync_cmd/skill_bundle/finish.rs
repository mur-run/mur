//! Spec §5 step 6 (remove stale), step 7 (empty-dir cleanup), step 8 (final manifest).

use super::MANIFEST_FILE;
use super::atomic::write_manifest;
use super::fsops::{BundleFs, FileKind, TempNamer};
use super::resolver::{AncestorMode, Resolved, resolve};
use super::state::Plan;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

/// Step 6: `old_kept − new − deferred`. Returns what was actually removed.
pub(crate) fn remove_stale(
    fs: &dyn BundleFs,
    skill_dir: &Path,
    skill: &str,
    plan: &Plan,
    new: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut removed = BTreeSet::new();
    for rel in plan
        .old_kept
        .iter()
        .filter(|p| !new.contains(*p) && !plan.deferred.contains(*p))
    {
        match resolve(fs, skill_dir, rel, AncestorMode::Inspect) {
            Resolved::Accepted => {}
            Resolved::Rejected(why) => {
                tracing::warn!(
                    skill,
                    path = rel.as_str(),
                    reason = why.as_str(),
                    "bundle: stale path rejected, not removed"
                );
                continue;
            }
            Resolved::Unknown(e) => {
                tracing::warn!(skill, path = rel.as_str(), error = %e, "bundle: cannot check stale path, kept");
                continue;
            }
        }
        let p = skill_dir.join(rel);
        match fs.lstat(&p) {
            Ok(FileKind::File | FileKind::Symlink | FileKind::Other) => match fs.remove_file(&p) {
                Ok(()) => {
                    removed.insert(rel.clone());
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(skill, path = rel.as_str(), error = %e, "bundle: stale file not removed")
                }
            },
            Ok(FileKind::Dir) => {} // never remove_dir_all a manifest path
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(skill, path = rel.as_str(), error = %e, "bundle: cannot inspect stale path")
            }
        }
    }
    removed
}

/// Step 7: non-recursive `remove_dir` on the parents of removed files,
/// deepest first, never above the bundle root and never the skill dir.
pub(crate) fn cleanup_empty_dirs(fs: &dyn BundleFs, skill_dir: &Path, removed: &BTreeSet<String>) {
    let mut dirs = BTreeSet::new();
    for rel in removed {
        let segs: Vec<&str> = rel.split('/').collect();
        for depth in 1..segs.len() {
            dirs.insert(segs[..depth].join("/"));
        }
    }
    let mut ordered: Vec<String> = dirs.into_iter().collect();
    ordered.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    for rel in ordered {
        let p = skill_dir.join(&rel);
        if matches!(fs.lstat(&p), Ok(FileKind::Dir)) {
            let _ = fs.remove_dir(&p); // not empty / gone: ignored
        }
    }
}

/// Step 8: deferred paths stay unchecked; others are resolved again and kept
/// if a regular file or symlink, or if the check fails transiently.
pub(crate) fn final_manifest_set(
    fs: &dyn BundleFs,
    skill_dir: &Path,
    skill: &str,
    m1: &BTreeSet<String>,
    deferred: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for rel in m1 {
        if deferred.contains(rel) {
            out.insert(rel.clone());
            continue;
        }
        match resolve(fs, skill_dir, rel, AncestorMode::Inspect) {
            Resolved::Rejected(_) => continue,
            Resolved::Unknown(_) => {
                out.insert(rel.clone());
                continue;
            }
            Resolved::Accepted => {}
        }
        match fs.lstat(&skill_dir.join(rel)) {
            Ok(FileKind::File | FileKind::Symlink | FileKind::Other) => {
                out.insert(rel.clone());
            }
            Ok(FileKind::Dir) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(skill, path = rel.as_str(), error = %e, "bundle: cannot inspect path, kept in manifest");
                out.insert(rel.clone());
            }
        }
    }
    out
}

pub(crate) fn write_final_manifest(
    fs: &dyn BundleFs,
    namer: &dyn TempNamer,
    skill_dir: &Path,
    set: &BTreeSet<String>,
) -> io::Result<()> {
    if set.is_empty() {
        return match fs.remove_file(&skill_dir.join(MANIFEST_FILE)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
    }
    write_manifest(fs, namer, skill_dir, set)
}
