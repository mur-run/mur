//! Owner markers for build lanes (sealed build-lane routing §3.5, #2783).
//!
//! Once rule 2 routes output into the main checkout, its `target/<subdir>/`
//! holds lanes owned by tracks and worktrees that are not under that
//! checkout's own `.worktrees/`. The old liveness rule (worktree presence)
//! would judge them orphans and delete them mid-build. Each lane therefore
//! gets a marker naming its owner: `<root>/.owners/<name>.json`, holding the
//! owner's path and the runtime's pid.
//!
//! The marker is a sibling, not a file inside the lane: a warm clone only
//! runs while the lane dir does not exist yet.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// Directory under `target/<subdir>/` holding every lane's marker.
pub const OWNERS_DIR: &str = ".owners";
const MARKER_EXT: &str = "json";

/// Who a lane belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneOwner {
    /// The turn track or worktree whose builds use the lane.
    pub path: PathBuf,
    /// The runtime process that routed the build there.
    pub pid: u32,
}

impl LaneOwner {
    /// Kept while its pid is alive **or** its path exists (spec Q6). A
    /// restart must not throw away a long-lived worktree's build cache.
    pub fn is_live(&self) -> bool {
        mur_common::lock_file::pid_alive(self.pid) || self.path.exists()
    }
}

/// `<root>/.owners/<name>.json`.
pub fn marker_path(root: &Path, name: &str) -> PathBuf {
    root.join(OWNERS_DIR).join(format!("{name}.{MARKER_EXT}"))
}

/// The marker for lane `name`, if there is a readable one.
pub fn read_owner(root: &Path, name: &str) -> Option<LaneOwner> {
    serde_json::from_slice(&std::fs::read(marker_path(root, name)).ok()?).ok()
}

/// Write (or refresh) lane `name`'s marker. Atomic: temp file plus rename, so
/// a sweep never reads half a marker. A no-op when it already says the same.
pub fn write_owner(root: &Path, name: &str, owner: &LaneOwner) -> io::Result<()> {
    if read_owner(root, name).as_ref() == Some(owner) {
        return Ok(());
    }
    let path = marker_path(root, name);
    let dir = root.join(OWNERS_DIR);
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(owner)?)?;
    std::fs::rename(&tmp, &path)
}

/// Drop lane `name`'s marker. Missing is success.
pub fn remove_owner(root: &Path, name: &str) {
    let _ = std::fs::remove_file(marker_path(root, name));
}
