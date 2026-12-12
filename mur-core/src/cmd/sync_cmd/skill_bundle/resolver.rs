//! The one path resolver used by steps 3, 3b, 4, 6, 7 and 8 (spec §5 Path safety).

use super::fsops::{BundleFs, FileKind};
use mur_common::skill::types::SKILL_BUNDLE_SUBDIRS;
use std::io;
use std::path::{Component, Path};

#[derive(Debug)]
pub(crate) enum Resolved {
    Accepted,
    /// Structural failure; the reason names the path and the rule.
    Rejected(String),
    /// A non-`NotFound` `symlink_metadata` error on an ancestor.
    Unknown(io::Error),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AncestorMode {
    /// Missing ancestors are created with non-recursive `create_dir`.
    Write,
    /// A missing ancestor means nothing is there; nothing is created.
    Inspect,
}

/// Raw-string and component checks (before any filesystem call).
pub(crate) fn check_relpath_str(rel: &str) -> Result<(), String> {
    // `\n` / `\r` would split one path into several manifest lines (the
    // manifest is newline-delimited), letting a crafted name smuggle in a
    // user's path and get it deleted as "installed by MUR".
    if rel.contains(['\\', '\0', '\n', '\r']) {
        return Err(format!("{rel:?}: contains a backslash, NUL, or line break"));
    }
    let segs: Vec<&str> = rel.split('/').collect();
    if segs.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return Err(format!("{rel:?}: empty, `.` or `..` segment"));
    }
    if !Path::new(rel)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(format!("{rel:?}: not a plain relative path"));
    }
    if segs.len() < 2 || !SKILL_BUNDLE_SUBDIRS.contains(&segs[0]) {
        return Err(format!(
            "{rel:?}: must be a file under one of {SKILL_BUNDLE_SUBDIRS:?}"
        ));
    }
    Ok(())
}

/// Check every ancestor between `skill_dir` (already verified, step 2) and
/// the file's parent. The final component is left to the caller.
pub(crate) fn resolve(
    fs: &dyn BundleFs,
    skill_dir: &Path,
    rel: &str,
    mode: AncestorMode,
) -> Resolved {
    if let Err(why) = check_relpath_str(rel) {
        return Resolved::Rejected(why);
    }
    let segs: Vec<&str> = rel.split('/').collect();
    let mut cur = skill_dir.to_path_buf();
    for seg in &segs[..segs.len() - 1] {
        cur.push(seg);
        match fs.lstat(&cur) {
            Ok(FileKind::Dir) => {}
            Ok(_) => {
                return Resolved::Rejected(format!(
                    "{rel:?}: ancestor {} is not a real directory",
                    cur.display()
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => match mode {
                AncestorMode::Inspect => return Resolved::Accepted,
                AncestorMode::Write => {
                    if let Err(e) = fs.create_dir(&cur) {
                        return Resolved::Unknown(e);
                    }
                }
            },
            Err(e) => return Resolved::Unknown(e),
        }
    }
    Resolved::Accepted
}
