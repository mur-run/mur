//! Writing `actions.yaml`, and what to do when that fails.

use super::{RecordHook, Reject, to_yaml};
use anyhow::Context;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Added to the name of a file that misses the latest action. Replay does not
/// look for it, and the next save that works removes it.
const STALE_SUFFIX: &str = ".stale";

fn stale_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(STALE_SUFFIX);
    name.into()
}

impl RecordHook {
    /// Save the run. When that fails, the older file looks complete but is
    /// not, so it is moved to where replay does not find it.
    pub(super) fn save(&self) -> Result<(), Reject> {
        let Some(path) = &self.actions_path else {
            return Ok(());
        };
        let Err(error) = self.write(path) else {
            // Absent unless an earlier save failed.
            let _ = std::fs::remove_file(stale_path(path));
            return Ok(());
        };
        tracing::error!(error = %error, path = %path.display(), "persist actions.yaml failed");
        // Not a file: there is nothing replay could read.
        if path.is_dir() {
            return Err(Reject::NotSaved);
        }
        match std::fs::rename(path, stale_path(path)) {
            Ok(()) => Err(Reject::NotSaved),
            Err(e) if e.kind() == ErrorKind::NotFound => Err(Reject::NotSaved),
            Err(e) => {
                tracing::error!(error = %e, path = %path.display(), "stale actions.yaml could not be moved");
                Err(Reject::StaleFile)
            }
        }
    }

    /// Temp file and rename, so a failure never leaves half a recording.
    fn write(&self, path: &Path) -> anyhow::Result<()> {
        #[cfg(test)]
        anyhow::ensure!(!self.fail_saves, "save failed on purpose");
        let parent = path
            .parent()
            .with_context(|| format!("actions path has no parent: {}", path.display()))?;
        std::fs::create_dir_all(parent)?;
        let mut temp = tempfile::Builder::new()
            .prefix(".actions-")
            .suffix(".yaml.tmp")
            .tempfile_in(parent)?;
        temp.write_all(to_yaml(&self.run)?.as_bytes())?;
        temp.persist(path)?;
        Ok(())
    }
}
