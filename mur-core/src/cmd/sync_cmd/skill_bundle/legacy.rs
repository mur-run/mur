//! Spec §5 step 3b. Runs before step 4, so nothing MUR writes can later be
//! mistaken for a legacy file. Creating the marker is the commit.

use super::atomic::write_manifest;
use super::fsops::{BundleFs, CreateErr, TempNamer};
use super::state::{LegacyAction, Plan};
use super::{LEGACY_MARKER_CONTENT, LEGACY_MARKER_FILE};
use std::path::Path;

pub(crate) fn commit_legacy(
    fs: &dyn BundleFs,
    namer: &dyn TempNamer,
    skill_dir: &Path,
    skill: &str,
    plan: &Plan,
) -> Result<(), String> {
    let LegacyAction::Commit { write_m0 } = plan.legacy else {
        return Ok(());
    };
    if write_m0 {
        write_manifest(fs, namer, skill_dir, &plan.old_valid)
            .map_err(|e| format!("{}: legacy M0 write failed: {e}", skill_dir.display()))?;
    }
    let marker = skill_dir.join(LEGACY_MARKER_FILE);
    match fs.write_new(&marker, LEGACY_MARKER_CONTENT) {
        Ok(()) | Err(CreateErr::Exists) => Ok(()),
        Err(CreateErr::Write(e)) => {
            tracing::warn!(skill, path = %marker.display(), error = %e, "bundle: legacy marker content not written; empty marker still counts");
            Ok(())
        }
        Err(CreateErr::Create(e)) => Err(format!(
            "{}: legacy marker create failed: {e}",
            marker.display()
        )),
    }
}
