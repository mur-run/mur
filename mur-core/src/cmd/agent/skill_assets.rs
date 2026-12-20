//! Carry a skill bundle's asset directories (`references/`, `scripts/`,
//! `assets/`) from a local source into an installed skill directory.
//!
//! Shared by `mur agent skill add` and the local-source path of
//! `mur skill install`. Two-phase so a failure never leaves a half-upgraded
//! skill: [`stage_bundle_assets`] does every fallible copy into a hidden
//! staging directory BEFORE the caller writes the new manifest, and
//! [`StagedAssets::commit`] then swaps the staged trees in with renames.
//! Dropping an uncommitted [`StagedAssets`] removes the staging directory, so
//! an early return leaves the previous install exactly as it was.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::addon::import::{copy_bundle, validate_bundle};

/// The sibling directories a lone manifest may reference (issue #005).
///
/// An explicit list, not "everything next to the manifest": the source is a
/// single file whose parent directory belongs to the user, not to the skill.
/// Copying that parent wholesale would sweep in unrelated files — and when
/// the parent is `MUR_HOME`, into the destination being written. The
/// GitHub/plugin paths differ because there the directory handed to
/// `copy_bundle` IS the bundle.
pub(crate) const BUNDLE_ASSET_DIRS: [&str; 3] = ["references", "scripts", "assets"];

/// Hidden name of the per-install staging directory inside the skill dir.
/// The loader only reads `skill.yaml`, so a leftover never loads as content.
const STAGING_DIR: &str = ".assets-staging";

/// Directory holding the bundle whose manifest is `manifest`. A bare file
/// name (`skill.yaml`) has an empty parent, which means the current
/// directory — not "no bundle".
pub(crate) fn bundle_src_dir(manifest: &Path) -> PathBuf {
    match manifest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Asset trees copied into staging, not yet visible in the skill directory.
#[must_use = "staged assets are discarded unless committed"]
pub(crate) struct StagedAssets {
    dest_dir: PathBuf,
    staging: PathBuf,
    /// We created `dest_dir`; on abort remove it again if still empty.
    created_dest: bool,
    committed: bool,
}

/// Phase 1: validate and copy the bundle's asset dirs into staging.
///
/// Writes nothing visible: a symlinked asset root, a symlink anywhere inside,
/// or a copy error fails here, before the caller writes the manifest.
pub(crate) fn stage_bundle_assets(manifest: &Path, dest_dir: &Path) -> Result<StagedAssets> {
    let src_dir = bundle_src_dir(manifest);
    let mut present = Vec::new();
    for asset in BUNDLE_ASSET_DIRS {
        let from = src_dir.join(asset);
        // symlink_metadata, not is_dir(): `is_dir` follows a symlinked
        // `references` out of the bundle; copy_bundle only checks entries
        // *inside* the directory it is handed.
        let meta = match fs::symlink_metadata(&from) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("stat {}", from.display())),
        };
        if meta.file_type().is_symlink() {
            bail!(
                "skill asset dir {} is a symlink; refusing install",
                from.display()
            );
        }
        if !meta.is_dir() {
            continue;
        }
        validate_bundle(&from).with_context(|| format!("skill assets in {}", from.display()))?;
        present.push((asset, from));
    }

    let created_dest = !dest_dir.exists();
    let staging = dest_dir.join(STAGING_DIR);
    let staged = StagedAssets {
        dest_dir: dest_dir.to_path_buf(),
        staging: staging.clone(),
        created_dest,
        committed: false,
    };
    // A crash in an earlier run can leave staging behind; start clean.
    remove_path(&staging)?;
    fs::create_dir_all(&staging).with_context(|| format!("create {}", staging.display()))?;
    for (asset, from) in present {
        let to = staging.join(asset);
        fs::create_dir_all(&to).with_context(|| format!("create {}", to.display()))?;
        copy_bundle(&from, &to)
            .with_context(|| format!("copy skill assets from {}", from.display()))?;
    }
    Ok(staged)
}

impl StagedAssets {
    /// Phase 2: replace each asset dir in the skill directory with the staged
    /// copy. An asset dir the new bundle lacks is removed, so a reinstall
    /// never keeps files the new version dropped. Only renames and removals
    /// remain at this point; every copy already succeeded.
    pub(crate) fn commit(mut self) -> Result<()> {
        for asset in BUNDLE_ASSET_DIRS {
            let live = self.dest_dir.join(asset);
            let staged = self.staging.join(asset);
            remove_path(&live)?;
            if staged.exists() {
                fs::rename(&staged, &live).with_context(|| {
                    format!("move {} into place at {}", staged.display(), live.display())
                })?;
            }
        }
        self.committed = true;
        remove_path(&self.staging)
    }
}

impl Drop for StagedAssets {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let _ = fs::remove_dir_all(&self.staging);
        if self.created_dest {
            // Only succeeds while empty — never deletes a manifest.
            let _ = fs::remove_dir(&self.dest_dir);
        }
    }
}

/// Remove a file, directory tree, or symlink at `path`; absent is fine.
/// Never follows a symlink: a link is unlinked, not its target emptied.
fn remove_path(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
    };
    let res = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    res.with_context(|| format!("remove {}", path.display()))
}

#[cfg(test)]
#[path = "skill_assets_tests.rs"]
mod tests;
