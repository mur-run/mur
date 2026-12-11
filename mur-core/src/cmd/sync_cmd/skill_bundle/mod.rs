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

#[allow(unused_imports)] // consumed from Task 3 on; Task 10 removes this allow
pub(crate) use fsops::{BundleFs, ProcessTempNamer, RealFs, TempNamer};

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
