//! Builtin skill bundle install (spec 2026-12-11 §5). `install_skill_bundle`
//! (Task 9) runs steps 1–8 for one skill. Every filesystem call goes through
//! `BundleFs` so tests can fault-inject it (plan assumption A2). Invariant:
//! no `Drop` impl in this module performs filesystem cleanup.

mod apply;
mod atomic;
mod finish;
mod fsops;
mod legacy;
mod lock;
mod resolver;
mod state;
#[cfg(test)]
mod tests;

pub(crate) use fsops::{BundleFs, ProcessTempNamer, RealFs, TempNamer};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

/// Per-skill manifest of the relpaths MUR wrote (spec §5).
pub(crate) const MANIFEST_FILE: &str = ".mur-bundle-manifest";
/// Advisory lock file at the skill's top level (spec §5 step 2).
pub(crate) const LOCK_FILE: &str = ".mur-bundle.lock";
/// Marks the one-time legacy migration as committed (spec §5 step 3b).
pub(crate) const LEGACY_MARKER_FILE: &str = ".mur-legacy-migrated";
/// Best-effort marker content; only the file's existence matters.
pub(crate) const LEGACY_MARKER_CONTENT: &[u8] = b"1\n";
/// Infix of every temp file name: `.<file>.mur-tmp-<suffix>`.
pub(crate) const TEMP_TAG: &str = ".mur-tmp-";
/// Skills that had bundle files before manifests existed, with the exact
/// paths the deleted `bundle_assets` table wrote (spec §5 step 3).
pub(crate) const LEGACY_BUNDLES: &[(&str, &[&str])] = &[(
    "browser",
    &[
        "references/auth.md",
        "references/testing.md",
        "references/automation.md",
    ],
)];

/// The legacy list for `skill`, or empty when it has none.
pub(crate) fn legacy_paths(skill: &str) -> &'static [&'static str] {
    LEGACY_BUNDLES
        .iter()
        .find(|(name, _)| *name == skill)
        .map(|(_, paths)| *paths)
        .unwrap_or(&[])
}

/// One bundle file of a skill (a row of `BUILTIN_SKILL_BUNDLES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BundleEntry {
    pub(crate) relpath: &'static str,
    pub(crate) bytes: &'static [u8],
    pub(crate) is_exec: bool,
}

/// One builtin skill's bundle table slice.
pub(crate) struct BundleSkill<'a> {
    pub(crate) name: &'a str,
    pub(crate) entries: &'a [BundleEntry],
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BundleOutcome {
    /// No entries and no manifest: nothing read, nothing created.
    Untouched,
    /// Skipped or stopped early with a warn (spec §5 failure table).
    Skipped,
    /// Steps 1–8 ran (individual entries may still have failed or conflicted).
    Completed,
}

/// Spec §5 preamble: run only when the skill has table entries or already
/// has a manifest. An inconclusive check runs it, so step 3 can warn.
pub(crate) fn needs_bundle_install(
    fs: &dyn BundleFs,
    skill_dir: &Path,
    entries: &[BundleEntry],
) -> bool {
    if !entries.is_empty() {
        return true;
    }
    !matches!(fs.lstat(&skill_dir.join(MANIFEST_FILE)), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

/// Steps 2–8 for one skill; step 1 (shadowing) is the caller's check.
pub(crate) fn install_skill_bundle(
    fs: &dyn BundleFs,
    namer: &dyn TempNamer,
    skills_root: &Path,
    skill: &BundleSkill,
) -> BundleOutcome {
    let name = skill.name;
    let dir = skills_root.join(name);
    // A skill with a legacy list must run even with an empty table, or its
    // pre-manifest files could never be cleaned up once a release drops them.
    let has_legacy = !legacy_paths(name).is_empty();
    if !has_legacy && !needs_bundle_install(fs, &dir, skill.entries) {
        return BundleOutcome::Untouched;
    }
    let _lock = match lock::lock_skill_dir(fs, &dir) {
        Ok(l) => l,
        Err(why) => {
            tracing::warn!(skill = name, path = %dir.display(), reason = why.as_str(), "bundle: install skipped");
            return BundleOutcome::Skipped;
        }
    };
    let plan = match state::plan_skill(fs, &dir, name, skill.entries) {
        state::Step3::Proceed(p) => p,
        state::Step3::Skip(why) => {
            tracing::warn!(skill = name, path = %dir.display(), reason = why.as_str(), "bundle: install skipped");
            return BundleOutcome::Skipped;
        }
    };
    if let Err(why) = legacy::commit_legacy(fs, namer, &dir, name, &plan) {
        tracing::warn!(skill = name, path = %dir.display(), reason = why.as_str(), "bundle: legacy migration not committed, install skipped");
        return BundleOutcome::Skipped;
    }
    let confirmed = apply::write_entries(fs, namer, &dir, name, &plan);
    let m1 = apply::m1_set(&plan, &confirmed);
    if let Err(e) = apply::write_m1(fs, namer, &dir, &m1) {
        tracing::warn!(skill = name, path = %dir.join(MANIFEST_FILE).display(), error = %e, "bundle: manifest not written, stale removal skipped");
        return BundleOutcome::Skipped;
    }
    let new: BTreeSet<String> = skill
        .entries
        .iter()
        .map(|e| e.relpath.to_string())
        .collect();
    let removed = finish::remove_stale(fs, &dir, name, &plan, &new);
    finish::cleanup_empty_dirs(fs, &dir, &removed);
    let fin = finish::final_manifest_set(fs, &dir, name, &m1, &plan.deferred);
    if let Err(e) = finish::write_final_manifest(fs, namer, &dir, &fin) {
        tracing::warn!(skill = name, path = %dir.join(MANIFEST_FILE).display(), error = %e, "bundle: final manifest not written; next install converges");
    }
    BundleOutcome::Completed
}

/// Row shape of the generated `BUILTIN_SKILL_BUNDLES` table (Task 1).
pub(crate) type BundleTable = [(&'static str, &'static str, &'static [u8], bool)];

pub(crate) fn entries_for(table: &'static BundleTable, skill: &str) -> Vec<BundleEntry> {
    table
        .iter()
        .filter(|(s, ..)| *s == skill)
        .map(|&(_, relpath, bytes, is_exec)| BundleEntry {
            relpath,
            bytes,
            is_exec,
        })
        .collect()
}

/// Runs for every builtin name (not only table skills), so a skill whose
/// last bundle file was dropped still has its manifest cleaned up.
pub(crate) fn install_builtin_bundles(
    fs: &dyn BundleFs,
    namer: &dyn TempNamer,
    skills_root: &Path,
    names: &[&str],
    shadowed: &std::collections::HashSet<&str>,
    table: &'static BundleTable,
) {
    for name in names {
        if shadowed.contains(name) {
            continue; // step 1: shadowed skills are not read or written
        }
        let entries = entries_for(table, name);
        install_skill_bundle(
            fs,
            namer,
            skills_root,
            &BundleSkill {
                name,
                entries: &entries,
            },
        );
    }
    for (skill, rel, ..) in table {
        if !names.contains(skill) {
            tracing::warn!(
                skill,
                path = rel,
                "bundle: table skill is not in the builtin install list"
            );
        }
    }
}
