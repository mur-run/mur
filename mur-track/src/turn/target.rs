//! Per-turn Cargo target dirs (lanes): `<checkout>/target/<subdir>/<name>/`.
//!
//! The dir lives under a checkout's own `target/` because that is the path
//! the sandbox lets build scripts execute from; the track's private `target/`
//! is not. Which checkout is [`super::lane::resolve_build_lane`]'s call.
//!
//! Liveness: a lane with an owner marker ([`super::lane_owner`]) is live while
//! its owner's pid is alive or its path exists. A markerless lane (an older
//! runtime, or a marker not written yet) is live while
//! `<checkout>/.worktrees/<name>` exists, and is never swept before the
//! grace period has passed.

use super::WORKTREES_DIR;
use super::lane_owner::{OWNERS_DIR, read_owner, remove_owner};
use super::reclaim::LEGACY_GRACE;
use crate::backend::cow::TMP_SUFFIX;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The project's Cargo target dir, relative to the project root.
pub const PROJECT_TARGET_DIR: &str = "target";

/// Prefix of a turn dir that has been renamed aside for deletion.
const TRASH_PREFIX: &str = ".trash-";

/// Extra attempts at deleting a renamed-aside dir. Windows reports a dir that
/// another thread is deleting as `PermissionDenied` rather than `NotFound`, so
/// a concurrent sweep briefly makes our delete fail; it settles in a few ms.
const TRASH_DELETE_RETRIES: u32 = 5;
const TRASH_DELETE_BACKOFF: Duration = Duration::from_millis(20);

/// `<project>/target/<subdir>/<track_name>`.
pub fn turn_target_dir(project: &Path, subdir: &str, track_name: &str) -> PathBuf {
    project
        .join(PROJECT_TARGET_DIR)
        .join(subdir)
        .join(track_name)
}

/// Delete a turn dir. Idempotent, and safe to race with itself and with
/// [`sweep_orphan_turn_targets`]: the dir is first renamed to a unique
/// `.trash-*` sibling, so exactly one caller wins the rename and the rest see
/// `NotFound`, which counts as success.
pub fn remove_turn_target(dir: &Path) -> io::Result<()> {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Ok(());
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let trash = parent.join(format!(
        "{TRASH_PREFIX}{}-{}-{nanos}",
        name.to_string_lossy(),
        std::process::id()
    ));
    // Losing the rename to another remover is success. Unix says NotFound;
    // Windows may say PermissionDenied, so judge by whether `dir` is gone.
    if let Err(e) = std::fs::rename(dir, &trash) {
        return if dir.exists() { Err(e) } else { Ok(()) };
    }
    // The winner of the rename drops the marker: the lane it named is gone.
    remove_owner(parent, &name.to_string_lossy());
    delete_trash(&trash)
}

/// Delete a dir we renamed aside. A sweep may be clearing it concurrently;
/// whichever error that causes, the dir ending up gone is success.
fn delete_trash(trash: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::remove_dir_all(trash) {
            Ok(()) => return Ok(()),
            Err(_) if !trash.exists() => return Ok(()),
            Err(e) if attempt >= TRASH_DELETE_RETRIES => return Err(e),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(TRASH_DELETE_BACKOFF * attempt);
            }
        }
    }
}

/// What [`sweep_orphan_turn_targets`] did.
#[derive(Debug, Default)]
pub struct SweepReport {
    pub removed: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
}

/// The turn a dir under `target/<subdir>/` belongs to: its own name, or for a
/// warm-cache scratch dir `<turn>.tmp-<pid>`, the `<turn>` part.
fn owning_turn(name: &std::ffi::OsStr) -> std::ffi::OsString {
    let lossy = name.to_string_lossy();
    match lossy.rsplit_once(TMP_SUFFIX) {
        Some((turn, pid))
            if !turn.is_empty() && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) =>
        {
            turn.into()
        }
        _ => name.to_os_string(),
    }
}

/// [`sweep_lane_root`] over `<project>/target/<subdir>/`, judging markerless
/// lanes against `<project>/.worktrees/` with [`LEGACY_GRACE`].
pub fn sweep_orphan_turn_targets(project: &Path, subdir: &str) -> SweepReport {
    sweep_lane_root(
        &project.join(PROJECT_TARGET_DIR).join(subdir),
        &project.join(WORKTREES_DIR),
        LEGACY_GRACE,
    )
}

/// Remove every dead lane under `root`, plus leftover `.trash-*` dirs from an
/// interrupted delete and markers whose lane and owner are both gone.
///
/// A lane (`<name>`, or a warm-cache scratch `<name>.tmp-<pid>` judged by
/// `<name>`) is kept when its marker's owner is live. Without a marker it is
/// kept while `<worktrees>/<name>` exists or it is younger than `grace`. A
/// missing `root` is an empty report, not an error.
pub fn sweep_lane_root(root: &Path, worktrees: &Path, grace: Duration) -> SweepReport {
    let mut report = SweepReport::default();
    let Ok(entries) = std::fs::read_dir(root) else {
        return report;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = entry.path();
        let lossy = name.to_string_lossy();
        if lossy == OWNERS_DIR {
            continue;
        }
        if lossy.starts_with(TRASH_PREFIX) {
            // Another runtime may be deleting it right now; losing that race
            // is fine, so errors are ignored.
            let _ = std::fs::remove_dir_all(&path);
            continue;
        }
        let owner = owning_turn(&name);
        let live = match read_owner(root, &owner.to_string_lossy()) {
            Some(o) => o.is_live(),
            None => worktrees.join(&owner).exists() || younger_than(&path, grace),
        };
        if live {
            continue;
        }
        match remove_turn_target(&path) {
            Ok(()) => report.removed.push(path),
            Err(e) => report.failed.push((path, e.to_string())),
        }
    }
    sweep_stale_markers(root);
    report
}

/// True when `path` changed less than `grace` ago. An unreadable age counts
/// as young: a dir we cannot judge is kept.
fn younger_than(path: &Path, grace: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| t.elapsed().map_or(true, |age| age < grace))
        .unwrap_or(true)
}

/// Drop markers whose lane dir is gone and whose owner is dead.
fn sweep_stale_markers(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root.join(OWNERS_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_stem().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.extension().is_none_or(|e| e != "json") || root.join(name).exists() {
            continue;
        }
        if read_owner(root, name).is_some_and(|o| !o.is_live()) {
            remove_owner(root, name);
        }
    }
}
