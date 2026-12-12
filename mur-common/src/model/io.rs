//! Cross-process serialization for `models.yaml` writers.
//!
//! Every writer does load → mutate → save. Without a lock spanning that whole
//! cycle, two processes (the Hub and the `mur` CLI, two CLI invocations, a
//! fleet sync) that both load before either saves lose one update: the last
//! rename wins. [`ModelRegistry::update`] and [`ModelRegistry::lock`] hold an
//! advisory exclusive lock on a sidecar file for the whole cycle.

use super::ModelRegistry;
use fs2::FileExt;
use std::fs::File;
use std::path::{Path, PathBuf};

/// Suffix appended to the registry file name to get the sidecar lock file.
/// A sidecar (not the registry itself) because `save_to` replaces the
/// registry by rename, which would orphan a lock held on the old inode.
pub const LOCK_SUFFIX: &str = ".lock";

/// Sidecar lock path for a registry at `path` (`models.yaml` → `models.yaml.lock`).
pub fn lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(LOCK_SUFFIX);
    path.with_file_name(name)
}

/// Exclusive, cross-process hold on a registry file. Released on drop.
///
/// Advisory: it only excludes other writers that also take it, which is
/// every writer once they go through [`ModelRegistry::update`] / [`ModelRegistry::lock`].
#[must_use = "the registry is only locked while the guard is alive"]
pub struct RegistryLock {
    file: File,
    path: PathBuf,
}

impl RegistryLock {
    /// The registry file this guard protects.
    pub fn registry_path(&self) -> &Path {
        &self.path
    }

    /// Load the registry under this lock.
    pub fn load(&self) -> anyhow::Result<ModelRegistry> {
        ModelRegistry::load_from(&self.path)
    }

    /// Save `reg` under this lock.
    pub fn save(&self, reg: &ModelRegistry) -> anyhow::Result<()> {
        reg.save_to(&self.path)
    }
}

impl Drop for RegistryLock {
    fn drop(&mut self) {
        // Closing the handle releases the lock too; unlocking explicitly just
        // makes the release point independent of when the fd is closed.
        let _ = FileExt::unlock(&self.file);
    }
}

impl ModelRegistry {
    /// Block until this process holds the exclusive lock for `path`.
    ///
    /// Blocking: async callers should take it inside `spawn_blocking`.
    /// Use this when the critical section must span more than the registry
    /// (e.g. a Keychain write and its rollback); otherwise prefer [`Self::update`].
    pub fn lock(path: &Path) -> anyhow::Result<RegistryLock> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        // read+write, not append: `LockFileEx` on Windows needs write access.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path(path))?;
        file.lock_exclusive()?;
        Ok(RegistryLock {
            file,
            path: path.to_path_buf(),
        })
    }

    /// Load → mutate → save `path` with the lock held across the whole cycle.
    ///
    /// The file is written only when `f` returns `Ok`; an `Err` leaves it
    /// untouched. Returns whatever `f` returned.
    pub fn update<T>(
        path: &Path,
        f: impl FnOnce(&mut ModelRegistry) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let guard = Self::lock(path)?;
        let mut reg = guard.load()?;
        let out = f(&mut reg)?;
        guard.save(&reg)?;
        Ok(out)
    }
}
