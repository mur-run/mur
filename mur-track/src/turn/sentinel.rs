//! The turn base sentinel: `mur-turn-base.json` ([`BASE_FILE`]) in the
//! track's git dir, written at create and read back at open.

use super::{BASE_FILE, BaseState, TreeClone};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
pub(crate) struct Sentinel {
    pub(super) project: PathBuf,
    pub(super) base: BaseState,
    /// How the tree was cloned, so a reopened track can still checkpoint.
    #[serde(default)]
    pub(super) clone: Option<TreeClone>,
}

impl Sentinel {
    /// Write the sentinel into `git_dir`.
    pub(super) fn write(&self, git_dir: &Path) -> Result<()> {
        std::fs::write(git_dir.join(BASE_FILE), serde_json::to_vec(self)?)
            .context("write turn base")
    }

    /// Read the sentinel back from `git_dir`; `track` names the worktree in
    /// the error when there is none.
    pub(super) fn read(git_dir: &Path, track: &Path) -> Result<Self> {
        let raw = std::fs::read(git_dir.join(BASE_FILE))
            .with_context(|| format!("no turn base in {}: not a turn track?", track.display()))?;
        serde_json::from_slice(&raw).context("parse turn base")
    }
}
