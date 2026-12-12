//! Spec §5 step 4 (write every writable entry) and step 5 (write `M1`).

use super::atomic::{write_atomic, write_manifest};
use super::fsops::{BundleFs, TempNamer};
use super::resolver::{AncestorMode, Resolved, resolve};
use super::state::Plan;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

/// Returns the confirmed relpaths (rename succeeded).
pub(crate) fn write_entries(
    fs: &dyn BundleFs,
    namer: &dyn TempNamer,
    skill_dir: &Path,
    skill: &str,
    plan: &Plan,
) -> BTreeSet<String> {
    let mut confirmed = BTreeSet::new();
    for entry in &plan.writable {
        let rel = entry.relpath;
        let outcome = match resolve(fs, skill_dir, rel, AncestorMode::Write) {
            Resolved::Accepted => {
                write_atomic(fs, namer, &skill_dir.join(rel), entry.bytes, entry.is_exec)
            }
            Resolved::Rejected(why) => Err(io::Error::other(why)),
            Resolved::Unknown(e) => Err(e),
        };
        match outcome {
            Ok(()) => {
                confirmed.insert(rel.to_string());
            }
            Err(e) => tracing::warn!(skill, path = rel, error = %e, "bundle: entry not installed"),
        }
    }
    confirmed
}

pub(crate) fn m1_set(plan: &Plan, confirmed: &BTreeSet<String>) -> BTreeSet<String> {
    plan.old_kept.union(confirmed).cloned().collect()
}

pub(crate) fn write_m1(
    fs: &dyn BundleFs,
    namer: &dyn TempNamer,
    skill_dir: &Path,
    m1: &BTreeSet<String>,
) -> io::Result<()> {
    write_manifest(fs, namer, skill_dir, m1)
}
