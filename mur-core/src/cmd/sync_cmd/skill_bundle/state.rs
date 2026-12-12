//! Spec §5 step 3: read the previous state into memory and classify every
//! path in `old_valid ∪ new`. Nothing here writes to disk.

use super::fsops::{BundleFs, FileKind};
use super::resolver::{AncestorMode, Resolved, resolve};
use super::{BundleEntry, LEGACY_MARKER_FILE, MANIFEST_FILE, legacy_paths};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ManifestState {
    Missing,
    Present(BTreeSet<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LegacyAction {
    #[default]
    None,
    /// Step 3b must run; `write_m0` is true when `old_valid` is non-empty
    /// and there was no manifest.
    Commit { write_m0: bool },
}

#[derive(Debug, Default)]
pub(crate) struct Plan {
    pub(crate) old_valid: BTreeSet<String>,
    pub(crate) old_kept: BTreeSet<String>,
    pub(crate) deferred: BTreeSet<String>,
    pub(crate) writable: Vec<BundleEntry>,
    pub(crate) conflicts: BTreeSet<String>,
    pub(crate) blocked: BTreeSet<String>,
    pub(crate) rejected: BTreeSet<String>,
    pub(crate) legacy: LegacyAction,
}

pub(crate) enum Step3 {
    Proceed(Plan),
    /// Skip the skill's bundle install; nothing was touched.
    Skip(String),
}

/// `NotFound` → `Missing`; every other failure is an error, never "missing".
pub(crate) fn read_manifest(fs: &dyn BundleFs, skill_dir: &Path) -> Result<ManifestState, String> {
    let p = skill_dir.join(MANIFEST_FILE);
    match fs.lstat(&p) {
        Ok(FileKind::File) => {}
        Ok(kind) => {
            return Err(format!(
                "{}: manifest is {kind:?}, not a regular file",
                p.display()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ManifestState::Missing),
        Err(e) => return Err(format!("{}: cannot inspect manifest: {e}", p.display())),
    }
    let bytes = match fs.read(&p) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ManifestState::Missing),
        Err(e) => return Err(format!("{}: cannot read manifest: {e}", p.display())),
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{}: manifest is not valid UTF-8", p.display()))?;
    Ok(ManifestState::Present(
        text.lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
    ))
}

/// Only existence matters (spec §5 step 3): an empty marker counts.
pub(crate) fn read_marker(fs: &dyn BundleFs, skill_dir: &Path) -> Result<bool, String> {
    let p = skill_dir.join(LEGACY_MARKER_FILE);
    match fs.lstat(&p) {
        Ok(FileKind::File) => Ok(true),
        Ok(kind) => Err(format!(
            "{}: legacy marker is {kind:?}, not a regular file",
            p.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!(
            "{}: cannot inspect legacy marker: {e}",
            p.display()
        )),
    }
}

/// `Ok(None)` = `NotFound`; any other error is returned, never "absent".
fn dest(fs: &dyn BundleFs, skill_dir: &Path, rel: &str) -> io::Result<Option<FileKind>> {
    match fs.lstat(&skill_dir.join(rel)) {
        Ok(k) => Ok(Some(k)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// `Ok(true)` only for a confirmed regular file; `Err` = inconclusive.
fn probe_legacy(fs: &dyn BundleFs, skill_dir: &Path, rel: &str) -> Result<bool, String> {
    match resolve(fs, skill_dir, rel, AncestorMode::Inspect) {
        Resolved::Accepted => match dest(fs, skill_dir, rel) {
            Ok(Some(FileKind::File)) => Ok(true),
            Ok(_) => Ok(false),
            Err(e) => Err(format!("{rel}: legacy probe inconclusive: {e}")),
        },
        Resolved::Rejected(_) => Ok(false),
        Resolved::Unknown(e) => Err(format!("{rel}: legacy probe inconclusive: {e}")),
    }
}

pub(crate) fn plan_skill(
    fs: &dyn BundleFs,
    skill_dir: &Path,
    skill: &str,
    new: &[BundleEntry],
) -> Step3 {
    let manifest = match read_manifest(fs, skill_dir) {
        Ok(m) => m,
        Err(why) => return Step3::Skip(why),
    };
    let legacy = legacy_paths(skill);
    let migrated = if legacy.is_empty() {
        true
    } else {
        match read_marker(fs, skill_dir) {
            Ok(b) => b,
            Err(why) => return Step3::Skip(why),
        }
    };
    let mut plan = Plan::default();
    let old: BTreeSet<String> = match manifest {
        ManifestState::Present(lines) => {
            if !migrated {
                plan.legacy = LegacyAction::Commit { write_m0: false };
            }
            lines
        }
        ManifestState::Missing if migrated => BTreeSet::new(),
        ManifestState::Missing => {
            let mut found = BTreeSet::new();
            for rel in legacy {
                match probe_legacy(fs, skill_dir, rel) {
                    Ok(true) => {
                        found.insert(rel.to_string());
                    }
                    Ok(false) => {}
                    Err(why) => return Step3::Skip(why),
                }
            }
            plan.legacy = LegacyAction::Commit {
                write_m0: !found.is_empty(),
            };
            found
        }
    };

    let mut accepted = BTreeSet::new();
    for rel in &old {
        match resolve(fs, skill_dir, rel, AncestorMode::Inspect) {
            Resolved::Accepted => {
                accepted.insert(rel.clone());
                plan.old_valid.insert(rel.clone());
            }
            Resolved::Rejected(why) => {
                tracing::warn!(
                    skill,
                    path = rel.as_str(),
                    reason = why.as_str(),
                    "bundle: manifest path rejected, dropped"
                );
                plan.rejected.insert(rel.clone());
            }
            Resolved::Unknown(e) => {
                tracing::warn!(skill, path = rel.as_str(), error = %e, "bundle: cannot check path, deferred");
                plan.old_valid.insert(rel.clone());
                plan.deferred.insert(rel.clone());
            }
        }
    }
    plan.old_kept = plan.old_valid.clone();
    for rel in &accepted {
        match dest(fs, skill_dir, rel) {
            // Blocked: not ours, dropped silently (Global Constraints).
            Ok(Some(FileKind::Dir)) => {
                plan.old_kept.remove(rel);
                plan.blocked.insert(rel.clone());
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(skill, path = rel.as_str(), error = %e, "bundle: cannot inspect destination, deferred");
                plan.deferred.insert(rel.clone());
            }
        }
    }

    for entry in new {
        let rel = entry.relpath;
        if plan.deferred.contains(rel) || plan.blocked.contains(rel) {
            continue;
        }
        if plan.old_valid.contains(rel) {
            // Owned and inspected: absent, file, symlink, or `Other`
            // (no spec row; handled like a regular file).
            plan.writable.push(*entry);
            continue;
        }
        let outcome = match resolve(fs, skill_dir, rel, AncestorMode::Inspect) {
            Resolved::Rejected(why) => {
                tracing::warn!(
                    skill,
                    path = rel,
                    reason = why.as_str(),
                    "bundle: table path rejected, not written"
                );
                plan.rejected.insert(rel.to_string());
                continue;
            }
            Resolved::Unknown(e) => Err(e),
            Resolved::Accepted => dest(fs, skill_dir, rel),
        };
        match outcome {
            Ok(None) => plan.writable.push(*entry),
            Ok(Some(_)) | Err(_) => {
                tracing::warn!(
                    skill,
                    path = rel,
                    "bundle: conflict, a file MUR did not install is at this path; delete it to let MUR install it"
                );
                plan.conflicts.insert(rel.to_string());
            }
        }
    }
    Step3::Proceed(plan)
}
