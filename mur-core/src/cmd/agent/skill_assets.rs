//! Install a local skill bundle — manifest plus its asset directories
//! (`references/`, `scripts/`, `assets/`) — into a skill directory.
//!
//! Shared by `mur agent skill add` and the local-source path of
//! `mur skill install`. The whole install runs under a per-skill file lock
//! so two installs of one skill never interleave. Inside the lock:
//! 1. every fallible copy (assets AND the new manifest) goes into a private
//!    staging dir, named per run, so nothing visible changes yet;
//! 2. the swap moves each live entry into a private backup dir, then moves
//!    each staged entry into place;
//! 3. if any step of the swap fails, what moved in is removed and the backup
//!    is moved back, so the previous version is restored as it was.
//!
//! The backup is deleted only once it is provably redundant (swap committed,
//! or rollback restored every entry). If a restore fails the backup is the
//! only copy of the previous version: it is left in place, named in the
//! error, and never matched by the stale-scratch sweep. A hard kill mid-swap
//! is out of scope; its staging dir is swept by the next install.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use mur_common::skill::SkillManifest;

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

/// The manifest file inside a skill directory.
const MANIFEST_FILE: &str = "skill.yaml";

/// Prefix of every per-run scratch dir inside the skill dir. Hidden, and
/// never named `skill.yaml`, so it never loads as content.
const SCRATCH_PREFIX: &str = ".assets-";
/// Staging scratch kind: disposable, swept when stale.
const STAGING_KIND: &str = "staging";
/// Backup scratch kind: may hold the only copy of the previous version, so
/// the sweep never touches it.
const BACKUP_KIND: &str = "backup";

/// Suffix of the per-skill lock file, kept next to (not inside) the skill
/// dir so it exists before the dir does. A file, so skill listings — which
/// only count directories — never see it.
const LOCK_SUFFIX: &str = ".install.lock";

/// Directory holding the bundle whose manifest is `manifest`. A bare file
/// name (`skill.yaml`) has an empty parent, which means the current
/// directory — not "no bundle".
pub(crate) fn bundle_src_dir(manifest: &Path) -> PathBuf {
    match manifest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Install `manifest` plus the asset dirs next to `src_manifest` into
/// `dest_dir`, replacing any previous version wholesale.
pub(crate) fn install_bundle(
    src_manifest: &Path,
    dest_dir: &Path,
    manifest: &SkillManifest,
) -> Result<()> {
    install_bundle_with(src_manifest, dest_dir, manifest, &mut |_, a, b| {
        fs::rename(a, b)
    })
}

/// Whether a registry install may remove asset dirs a previous local
/// bundle install left behind. Only the user's `--yes` is [`Allow`];
/// unattended callers always pass [`Refuse`].
///
/// [`Allow`]: AssetLossPolicy::Allow
/// [`Refuse`]: AssetLossPolicy::Refuse
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AssetLossPolicy {
    Refuse,
    Allow,
}

impl AssetLossPolicy {
    pub(crate) fn from_accept(accept: bool) -> Self {
        if accept { Self::Allow } else { Self::Refuse }
    }
}

/// Install `manifest` alone into `dest_dir`, replacing a previous (local
/// bundle) install wholesale. Same lock and swap as [`install_bundle`],
/// with nothing staged but the manifest, so the old assets go only if the
/// new manifest lands. Used for registry installs, whose `versions/<v>.yaml`
/// carries no bundle (#2991).
///
/// Under [`AssetLossPolicy::Refuse`] the asset check runs again *after*
/// taking the lock: a caller's earlier check can be overtaken by a local
/// install landing in between, and only the locked check is authoritative.
pub(crate) fn install_manifest_only(
    skill: &str,
    dest_dir: &Path,
    manifest: &SkillManifest,
    policy: AssetLossPolicy,
) -> Result<()> {
    install_manifest_only_with(skill, dest_dir, manifest, policy, &mut |_, a, b| {
        fs::rename(a, b)
    })
}

/// [`install_manifest_only`] with the swap's rename injectable.
pub(crate) fn install_manifest_only_with(
    skill: &str,
    dest_dir: &Path,
    manifest: &SkillManifest,
    policy: AssetLossPolicy,
    rename: &mut RenameFn<'_>,
) -> Result<()> {
    install_manifest_only_locking(skill, dest_dir, manifest, policy, rename, &mut lock_skill)
}

/// [`install_manifest_only_with`] with lock acquisition injectable, so a
/// test can land a local install exactly while this one waits for the lock.
pub(crate) fn install_manifest_only_locking(
    skill: &str,
    dest_dir: &Path,
    manifest: &SkillManifest,
    policy: AssetLossPolicy,
    rename: &mut RenameFn<'_>,
    acquire: &mut dyn FnMut(&Path) -> Result<fs::File>,
) -> Result<()> {
    let _lock = acquire(dest_dir)?;
    refuse_asset_loss(skill, dest_dir, policy == AssetLossPolicy::Allow)?;
    let created_dest = !dest_dir.exists();
    fs::create_dir_all(dest_dir).with_context(|| format!("create {}", dest_dir.display()))?;
    let res = install_locked(&[], dest_dir, manifest, rename);
    if res.is_err() && created_dest {
        let _ = fs::remove_dir(dest_dir);
    }
    res
}

/// Asset dirs currently installed in `dest_dir`, in [`BUNDLE_ASSET_DIRS`]
/// order. A missing `dest_dir` has none.
pub(crate) fn local_asset_dirs(dest_dir: &Path) -> Result<Vec<&'static str>> {
    let mut found = Vec::new();
    for asset in BUNDLE_ASSET_DIRS {
        if live_exists(&dest_dir.join(asset))? {
            found.push(asset);
        }
    }
    Ok(found)
}

/// Refuse a registry install that would remove asset dirs from `dest_dir`
/// unless the user passed `--yes` (#2991). Never deletes anything itself.
pub(crate) fn refuse_asset_loss(skill: &str, dest_dir: &Path, accept: bool) -> Result<()> {
    if accept {
        return Ok(());
    }
    let found = local_asset_dirs(dest_dir)?;
    if found.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = found.iter().map(|d| format!("{d}/")).collect();
    bail!(
        "skill '{skill}' has local asset dirs the registry version does not ship: {} \
         (in {}). Installing from the registry removes them; back up anything you \
         need, then pass --yes to continue.",
        list.join(", "),
        dest_dir.display()
    )
}

/// Which rename of the swap a [`RenameFn`] call performs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwapStep {
    /// Live entry -> backup.
    MoveOut,
    /// Staged entry -> live.
    MoveIn,
    /// Backup -> live, during rollback.
    Restore,
}

/// The swap's rename, injectable so tests can fail any single step.
pub(crate) type RenameFn<'a> = dyn FnMut(SwapStep, &Path, &Path) -> io::Result<()> + 'a;

/// [`install_bundle`] with the swap's rename injectable.
pub(crate) fn install_bundle_with(
    src_manifest: &Path,
    dest_dir: &Path,
    manifest: &SkillManifest,
    rename: &mut RenameFn<'_>,
) -> Result<()> {
    // Validate before taking the lock or creating anything: a refused
    // bundle writes nothing at all.
    let sources = validated_sources(&bundle_src_dir(src_manifest))?;

    let _lock = lock_skill(dest_dir)?;
    let created_dest = !dest_dir.exists();
    fs::create_dir_all(dest_dir).with_context(|| format!("create {}", dest_dir.display()))?;
    let res = install_locked(&sources, dest_dir, manifest, rename);
    if res.is_err() && created_dest {
        // Only succeeds while empty: never deletes anything we did not make.
        let _ = fs::remove_dir(dest_dir);
    }
    res
}

/// Asset dirs present in the bundle, each checked: the root itself must not
/// be a symlink (`is_dir` would follow it out of the bundle; `copy_bundle`
/// only checks entries *inside* the dir it is handed), and nothing inside
/// may be one either.
fn validated_sources(src_dir: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
    let mut present = Vec::new();
    for asset in BUNDLE_ASSET_DIRS {
        let from = src_dir.join(asset);
        let meta = match fs::symlink_metadata(&from) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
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
    Ok(present)
}

/// Exclusive per-skill install lock; released when the guard drops.
pub(crate) fn lock_skill(dest_dir: &Path) -> Result<fs::File> {
    let parent = dest_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = dest_dir
        .file_name()
        .ok_or_else(|| anyhow!("skill dir {} has no name", dest_dir.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let path = parent.join(format!(".{}{LOCK_SUFFIX}", name.to_string_lossy()));
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open lock {}", path.display()))?;
    fs2::FileExt::lock_exclusive(&file).with_context(|| format!("lock {}", path.display()))?;
    Ok(file)
}

/// Per-run scratch dir name: no other install can collide with it.
fn scratch_name(kind: &str) -> String {
    format!(
        "{SCRATCH_PREFIX}{kind}-{}-{:016x}",
        std::process::id(),
        rand::random::<u64>()
    )
}

/// True only for a name [`scratch_name`] generates for `kind` — exactly
/// `<prefix><kind>-<pid digits>-<16 hex>`. Anything else that merely starts
/// with the prefix (`.assets-notes`) is not ours and is left alone.
fn is_scratch_name(name: &str, kind: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(SCRATCH_PREFIX)
        .and_then(|r| r.strip_prefix(kind))
        .and_then(|r| r.strip_prefix('-'))
    else {
        return false;
    };
    let Some((pid, rand)) = rest.split_once('-') else {
        return false;
    };
    !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && rand.len() == 16
        && rand.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Does `path` exist (without following a symlink)? Only `NotFound` means
/// absent; any other error is surfaced, never mistaken for absence.
fn live_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
    }
}

/// How a swap ended, deciding whether its backup may be deleted.
enum SwapOutcome {
    /// Committed: the backup is the replaced version, no longer needed.
    Committed,
    /// Failed, but every entry was restored: the backup is empty/redundant.
    RolledBack(anyhow::Error),
    /// Failed and a restore failed too: the backup holds the only copy of
    /// part of the previous version and must survive.
    Unrecovered(anyhow::Error),
}

/// Everything after the lock: sweep, stage, swap. Staging is always
/// removed on the way out; the backup only when [`SwapOutcome`] says it is
/// redundant.
fn install_locked(
    sources: &[(&'static str, PathBuf)],
    dest_dir: &Path,
    manifest: &SkillManifest,
    rename: &mut RenameFn<'_>,
) -> Result<()> {
    sweep_stale_staging(dest_dir)?;
    let staging = dest_dir.join(scratch_name(STAGING_KIND));
    let backup = dest_dir.join(scratch_name(BACKUP_KIND));
    let outcome = match stage(sources, &staging, manifest) {
        Ok(staged) => swap(dest_dir, &staging, &backup, &staged, rename),
        Err(e) => SwapOutcome::RolledBack(e),
    };
    let _ = remove_path(&staging);
    match outcome {
        SwapOutcome::Committed => {
            let _ = remove_path(&backup);
            Ok(())
        }
        SwapOutcome::RolledBack(e) => {
            let _ = remove_path(&backup);
            Err(e)
        }
        SwapOutcome::Unrecovered(e) => Err(e),
    }
}

/// Remove staging dirs a crashed earlier run left behind. Safe only under
/// the lock: no live install of this skill can own them. Matches only the
/// exact generated staging name — never a backup (which may be the only
/// copy of a previous version) and never an unrelated `.assets-*` entry.
/// Only real directories qualify: staging is always created as one, so a
/// file or symlink wearing the name was not made by us and is left alone.
fn sweep_stale_staging(dest_dir: &Path) -> Result<()> {
    let rd = fs::read_dir(dest_dir).with_context(|| format!("read {}", dest_dir.display()))?;
    for entry in rd {
        let entry = entry.with_context(|| format!("read {}", dest_dir.display()))?;
        if !is_scratch_name(&entry.file_name().to_string_lossy(), STAGING_KIND) {
            continue;
        }
        // DirEntry::file_type does not follow symlinks.
        let is_dir = entry
            .file_type()
            .with_context(|| format!("stat {}", entry.path().display()))?
            .is_dir();
        if is_dir {
            remove_path(&entry.path())?;
        }
    }
    Ok(())
}

/// Copy assets and write the manifest into `staging`. Returns the entries
/// actually staged — recorded explicitly, never re-derived from `exists()`.
fn stage(
    sources: &[(&'static str, PathBuf)],
    staging: &Path,
    manifest: &SkillManifest,
) -> Result<Vec<&'static str>> {
    fs::create_dir_all(staging).with_context(|| format!("create {}", staging.display()))?;
    let mut staged = Vec::with_capacity(sources.len() + 1);
    for (asset, from) in sources {
        let to = staging.join(asset);
        fs::create_dir_all(&to).with_context(|| format!("create {}", to.display()))?;
        copy_bundle(from, &to)
            .with_context(|| format!("copy skill assets from {}", from.display()))?;
        staged.push(*asset);
    }
    mur_common::skill::write_to_dir(staging, manifest)
        .map_err(|e| anyhow!("stage manifest in {}: {e}", staging.display()))?;
    staged.push(MANIFEST_FILE);
    Ok(staged)
}

/// Move every live entry to `backup`, then every staged entry into place.
/// Any failure undoes exactly the moves that happened, newest first.
fn swap(
    dest_dir: &Path,
    staging: &Path,
    backup: &Path,
    staged: &[&'static str],
    rename: &mut RenameFn<'_>,
) -> SwapOutcome {
    if let Err(e) = fs::create_dir_all(backup) {
        return SwapOutcome::RolledBack(anyhow!(e).context(format!("create {}", backup.display())));
    }
    let mut moved_out: Vec<&str> = Vec::new();
    let mut moved_in: Vec<&str> = Vec::new();
    let mut step = || -> Result<()> {
        for entry in std::iter::once(MANIFEST_FILE).chain(BUNDLE_ASSET_DIRS) {
            let live = dest_dir.join(entry);
            if !live_exists(&live)? {
                continue;
            }
            rename(SwapStep::MoveOut, &live, &backup.join(entry))
                .with_context(|| format!("move aside {}", live.display()))?;
            moved_out.push(entry);
        }
        for entry in staged {
            let live = dest_dir.join(entry);
            rename(SwapStep::MoveIn, &staging.join(entry), &live)
                .with_context(|| format!("move {} into place", live.display()))?;
            moved_in.push(entry);
        }
        Ok(())
    };
    let Err(err) = step() else {
        return SwapOutcome::Committed;
    };

    let mut rollback_errs = Vec::new();
    let mut not_restored: Vec<&str> = Vec::new();
    for entry in moved_in.iter().rev() {
        if let Err(e) = remove_path(&dest_dir.join(entry)) {
            rollback_errs.push(format!("{e:#}"));
        }
    }
    for entry in moved_out.iter().rev() {
        if let Err(e) = rename(
            SwapStep::Restore,
            &backup.join(entry),
            &dest_dir.join(entry),
        ) {
            rollback_errs.push(format!("restore {entry}: {e}"));
            not_restored.push(entry);
        }
    }
    if rollback_errs.is_empty() {
        return SwapOutcome::RolledBack(
            err.context("skill install rolled back; previous version kept"),
        );
    }
    SwapOutcome::Unrecovered(err.context(format!(
        "skill install failed AND rollback was incomplete ({}); not restored: \
         {} — still in {}, move them back by hand",
        rollback_errs.join("; "),
        not_restored.join(", "),
        backup.display()
    )))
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
