//! Spec §5 step 2: the skill directory must be a real directory; an
//! exclusive advisory lock on `.mur-bundle.lock` serializes installers of
//! the same skill. Blocking, no timeout (critical section is local file I/O).

use super::LOCK_FILE;
use super::fsops::{BundleFs, FileKind};
use std::io;
use std::path::Path;

/// Held lock. Dropping it closes the descriptor, which releases the lock;
/// there is deliberately no `Drop` impl (plan Global Constraints).
pub(crate) struct SkillLock {
    _file: std::fs::File,
}

pub(crate) fn lock_skill_dir(fs: &dyn BundleFs, skill_dir: &Path) -> Result<SkillLock, String> {
    let shown = skill_dir.display();
    match fs.lstat(skill_dir) {
        Ok(FileKind::Dir) => {}
        Ok(kind) => {
            return Err(format!(
                "{shown}: skill directory is {kind:?}, not a real directory"
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Non-recursive: the parent `~/.mur/skills/` already exists.
            fs.create_dir(skill_dir)
                .map_err(|e| format!("{shown}: create_dir failed: {e}"))?;
        }
        Err(e) => return Err(format!("{shown}: cannot inspect skill directory: {e}")),
    }
    let lock_path = skill_dir.join(LOCK_FILE);
    match fs.lstat(&lock_path) {
        Ok(FileKind::File) => {}
        Ok(kind) => {
            return Err(format!(
                "{}: lock path is {kind:?}, not a regular file",
                lock_path.display()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!(
                "{}: cannot inspect lock file: {e}",
                lock_path.display()
            ));
        }
    }
    let file = fs
        .open_lock_file(&lock_path)
        .map_err(|e| format!("{}: cannot open lock file: {e}", lock_path.display()))?;
    fs2::FileExt::lock_exclusive(&file)
        .map_err(|e| format!("{}: cannot take lock: {e}", lock_path.display()))?;
    Ok(SkillLock { _file: file })
}
