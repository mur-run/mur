//! Warm a build lane from the `target/` it lives under.
//!
//! Runs once per turn, on its first build command: sweep orphaned turn dirs,
//! check the disk floor, then COW-clone the reusable parts of the main target
//! (see [`copy_build_cache_filtered`]), then bump every source file in the
//! track to now (see [`freshen_sources`]). Every failure is a skip — the build
//! then runs cold, never wrong.

use super::WORKTREES_DIR;
use super::lane::Lane;
use super::reclaim::LEGACY_GRACE;
use super::target::sweep_lane_root;
use crate::backend::cow::{CachePlan, CopyOutcome, copy_build_cache_filtered};
use mur_common::config::WarmBuildCacheConfig;
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

/// Bytes per GiB, for comparing free space against `min_free_gib`.
const BYTES_PER_GIB: u64 = 1 << 30;

/// What [`warm_build_cache`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum WarmOutcome {
    Warmed { elapsed: Duration },
    AlreadyWarm,
    Skipped(SkipReason),
}

/// Why a warm clone did not happen.
#[derive(Debug, PartialEq, Eq)]
pub enum SkipReason {
    Disabled,
    NoSourceTarget,
    NoCow,
    LowDisk { free_gib: u64, floor_gib: u64 },
    Failed(String),
}

/// Clone the lane's checkout target (`<checkout>/<rel>/target` — the main
/// checkout's under rule 2) into the lane, then freshen `sources` (the track
/// or worktree being built). Never fails: problems come back as
/// [`WarmOutcome::Skipped`].
pub fn warm_build_cache(lane: &Lane, sources: &Path, cfg: &WarmBuildCacheConfig) -> WarmOutcome {
    warm_with(
        lane,
        sources,
        cfg,
        available_space,
        copy_build_cache_filtered,
    )
}

type FreeSpace = fn(&Path) -> io::Result<u64>;
type Clone = fn(&Path, &Path, &CachePlan) -> anyhow::Result<CopyOutcome>;

fn available_space(p: &Path) -> io::Result<u64> {
    fs2::available_space(p)
}

fn warm_with(
    lane: &Lane,
    track: &Path,
    cfg: &WarmBuildCacheConfig,
    free: FreeSpace,
    clone: Clone,
) -> WarmOutcome {
    if !cfg.enabled {
        return WarmOutcome::Skipped(SkipReason::Disabled);
    }
    let subdir = lane.subdir.as_str();
    let dst = lane.dir();
    if dst.exists() {
        return WarmOutcome::AlreadyWarm;
    }
    let src = lane.target();
    if !src.is_dir() {
        return WarmOutcome::Skipped(SkipReason::NoSourceTarget);
    }
    // Before the floor check: an orphan sweep is what frees the space.
    sweep_lane_root(
        &lane.root(),
        &lane.checkout.join(WORKTREES_DIR),
        LEGACY_GRACE,
    );
    match free(&lane.checkout) {
        Ok(bytes) if bytes / BYTES_PER_GIB < cfg.min_free_gib => {
            return WarmOutcome::Skipped(SkipReason::LowDisk {
                free_gib: bytes / BYTES_PER_GIB,
                floor_gib: cfg.min_free_gib,
            });
        }
        Ok(_) => {}
        Err(e) => return WarmOutcome::Skipped(SkipReason::Failed(format!("free space: {e}"))),
    }
    let skip_top = [subdir.to_string()];
    let plan = CachePlan {
        skip_subdirs: &cfg.skip_subdirs,
        skip_top: &skip_top,
    };
    match clone(&src, &dst, &plan) {
        Ok(CopyOutcome::Copied { elapsed }) => match freshen_sources(track) {
            Ok(()) => WarmOutcome::Warmed { elapsed },
            Err(e) => {
                // Sources we could not bump may predate the cloned outputs.
                let _ = std::fs::remove_dir_all(&dst);
                WarmOutcome::Skipped(SkipReason::Failed(format!("freshen sources: {e}")))
            }
        },
        Ok(CopyOutcome::AlreadyPresent) => WarmOutcome::AlreadyWarm,
        Ok(CopyOutcome::SourceMissing) => WarmOutcome::Skipped(SkipReason::NoSourceTarget),
        Ok(CopyOutcome::Unsupported) => WarmOutcome::Skipped(SkipReason::NoCow),
        Err(e) => WarmOutcome::Skipped(SkipReason::Failed(e.to_string())),
    }
}

/// Set the mtime of every tracked and untracked (non-ignored) file in
/// `track` to now.
///
/// Cargo decides freshness by mtime alone, and the main target may have been
/// built from any checkout sharing it — so a track file can be older than the
/// cloned output yet differ in content. Bumping all of them makes every
/// workspace crate rebuild; registry and git deps are content-pinned and
/// still reuse the clone. Symlinks and missing (deleted) entries are skipped.
fn freshen_sources(track: &Path) -> anyhow::Result<()> {
    // A track that is not its own work tree root (deleted registration, or no
    // repo at all) makes git list the enclosing repository instead.
    let (top, dir) = super::git_toplevel(track)?;
    if top != dir {
        anyhow::bail!(
            "track {} is not a git work tree root (git answers for {})",
            dir.display(),
            top.display()
        );
    }
    let out = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(track)
        .output()?;
    if !out.status.success() {
        anyhow::bail!(
            "git ls-files: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let now = SystemTime::now();
    for rel in out.stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let path = track.join(String::from_utf8_lossy(rel).as_ref());
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
        open_for_mtime(&path)
            .and_then(|f| f.set_modified(now))
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// Open a file with just enough access to change its mtime. A read-only
/// handle works on Unix (`futimens` needs ownership, not write access), but
/// Windows `SetFileTime` needs `FILE_WRITE_ATTRIBUTES` on the handle.
fn open_for_mtime(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        /// `FILE_WRITE_ATTRIBUTES` from winnt.h.
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        std::fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        std::fs::File::open(path)
    }
}

#[cfg(test)]
#[path = "warm_tests.rs"]
mod tests;
