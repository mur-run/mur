//! Per-release checkpoints (reviewer spec §6): a copy of exactly the paths a
//! released call may delete, kept in the track's private git dir so it never
//! shows up as a changed file and goes away with the track.

use super::clone::leaf_fn;
use super::{BASE_FILE, TreeClone, TurnTrack, common_git_dir, remove_any};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

pub const CHECKPOINT_DIR: &str = "hitl-checkpoints";
/// A checkpoint of more entries than this is refused like one over the byte
/// cap, so a huge tree of tiny files cannot stall the gate.
pub const MAX_CHECKPOINT_ENTRIES: u64 = 200_000;

const MANIFEST: &str = "manifest.json";
const FILES: &str = "files";
/// Not in the id alphabet, so a half-written copy never has a valid id.
const PARTIAL_SUFFIX: &str = ".partial";

#[derive(Debug)]
pub enum CheckpointError {
    /// The track does not record how it was cloned.
    Unsupported,
    InvalidId(String),
    OverCap {
        bytes: u64,
        cap: u64,
    },
    TooManyEntries,
    Symlink(PathBuf),
    OutsideTrack(PathBuf),
    Io(std::io::Error),
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => write!(f, "this track cannot take checkpoints"),
            Self::InvalidId(id) => write!(f, "invalid checkpoint id {id:?}"),
            Self::OverCap { bytes, cap } => {
                write!(f, "checkpoint needs at least {bytes} bytes, cap is {cap}")
            }
            Self::TooManyEntries => write!(f, "more than {MAX_CHECKPOINT_ENTRIES} entries"),
            Self::Symlink(p) => write!(f, "{} is a symlink", p.display()),
            Self::OutsideTrack(p) => write!(f, "{} is outside the track", p.display()),
            Self::Io(e) => write!(f, "checkpoint I/O: {e}"),
        }
    }
}

impl std::error::Error for CheckpointError {}

impl From<std::io::Error> for CheckpointError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

fn other(e: anyhow::Error) -> CheckpointError {
    CheckpointError::Io(std::io::Error::other(format!("{e:#}")))
}

/// One requested path, relative to the track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointEntry {
    Copied(PathBuf),
    /// Not there at checkpoint time; `restore` leaves it alone.
    Absent(PathBuf),
}

#[derive(Default, Serialize, Deserialize)]
struct Manifest {
    entries: Vec<CheckpointEntry>,
    /// Every copied directory, parents first, with its mode. Kept here rather
    /// than on the copy: a read-only directory could not be filled or removed.
    dirs: Vec<(PathBuf, Option<u32>)>,
    /// Every copied file or nested symlink.
    files: Vec<PathBuf>,
}

impl TurnTrack {
    /// How this track was cloned; `None` for one created before it was recorded.
    pub fn clone_mode(&self) -> Option<TreeClone> {
        self.clone
    }

    /// Copy `paths` (absolute, inside the track) under `id`, all or nothing.
    pub fn checkpoint(
        &self,
        id: &str,
        paths: &[PathBuf],
        cap: u64,
    ) -> Result<String, CheckpointError> {
        let mode = self.clone.ok_or(CheckpointError::Unsupported)?;
        let dir = self.checkpoint_path(id)?;
        let m = self.plan(paths, cap)?;
        if dir.exists() {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
        }
        let partial = dir.with_file_name(format!("{id}{PARTIAL_SUFFIX}"));
        if partial.exists() {
            std::fs::remove_dir_all(&partial)?;
        }
        let written = (|| -> Result<(), CheckpointError> {
            let files = partial.join(FILES);
            std::fs::create_dir_all(&files)?;
            copy_all(&m, &self.path, &files, mode)?;
            let json = serde_json::to_vec(&m).map_err(std::io::Error::from)?;
            std::fs::write(partial.join(MANIFEST), json)?;
            std::fs::rename(&partial, &dir)?;
            Ok(())
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_dir_all(&partial);
            return Err(e);
        }
        Ok(id.to_string())
    }

    /// Put every path copied under `id` back as it was, replacing whatever is
    /// there now. The checkpoint is kept, so a failed restore can be retried.
    pub fn restore(&self, id: &str) -> Result<(), CheckpointError> {
        let mode = self.clone.ok_or(CheckpointError::Unsupported)?;
        let dir = self.checkpoint_path(id)?;
        let m: Manifest = serde_json::from_slice(&std::fs::read(dir.join(MANIFEST))?)
            .map_err(std::io::Error::from)?;
        let copied: Vec<&PathBuf> = m
            .entries
            .iter()
            .filter_map(|e| match e {
                CheckpointEntry::Copied(p) => Some(p),
                CheckpointEntry::Absent(_) => None,
            })
            .collect();
        // Every check first: a refusal must not leave half a restore.
        for rel in &copied {
            self.check_parents(rel)?;
        }
        for rel in &copied {
            let dst = self.path.join(rel);
            if std::fs::symlink_metadata(&dst).is_ok() {
                remove_any(&dst).map_err(other)?;
            }
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
        }
        copy_all(&m, &dir.join(FILES), &self.path, mode)?;
        // Children first: a parent may lose its write bit.
        for (rel, bits) in m.dirs.iter().rev() {
            set_mode(&self.path.join(rel), *bits)?;
        }
        Ok(())
    }

    /// Found through the project: inside a gutted track git would answer for
    /// the project itself (see [`TurnTrack::release`]).
    fn checkpoint_path(&self, id: &str) -> Result<PathBuf, CheckpointError> {
        let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if id.is_empty() || !id.chars().all(ok) {
            return Err(CheckpointError::InvalidId(id.into()));
        }
        let name = self
            .path
            .file_name()
            .ok_or_else(|| CheckpointError::OutsideTrack(self.path.clone()))?;
        let git_dir = common_git_dir(&self.project)
            .map_err(other)?
            .join("worktrees")
            .join(name);
        if !git_dir.join(BASE_FILE).is_file() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound).into());
        }
        Ok(git_dir.join(CHECKPOINT_DIR).join(id))
    }

    /// Check and size everything before a byte is written.
    fn plan(&self, paths: &[PathBuf], cap: u64) -> Result<Manifest, CheckpointError> {
        let mut rels = Vec::with_capacity(paths.len());
        for p in paths {
            let outside = || CheckpointError::OutsideTrack(p.clone());
            let rel = p.strip_prefix(&self.path).map_err(|_| outside())?;
            let plain = |c| matches!(c, Component::Normal(_));
            if rel.as_os_str().is_empty() || !rel.components().all(plain) {
                return Err(outside());
            }
            self.check_parents(rel)?;
            rels.push(rel.to_path_buf());
        }
        // Sorted, a directory comes before what is inside it, so `a a/b`
        // copies `a` once.
        rels.sort();
        rels.dedup();
        let mut m = Manifest::default();
        let (mut bytes, mut entries) = (0u64, 0u64);
        let mut covered: Vec<PathBuf> = Vec::new();
        for rel in rels {
            if covered.iter().any(|c| rel.starts_with(c)) {
                continue;
            }
            match std::fs::symlink_metadata(self.path.join(&rel)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    m.entries.push(CheckpointEntry::Absent(rel));
                    continue;
                }
                Err(e) => return Err(e.into()),
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(CheckpointError::Symlink(self.path.join(rel)));
                }
                Ok(_) => {}
            }
            let mut stack = vec![rel.clone()];
            while let Some(at) = stack.pop() {
                let abs = self.path.join(&at);
                let meta = std::fs::symlink_metadata(&abs)?;
                entries += 1;
                if entries > MAX_CHECKPOINT_ENTRIES {
                    return Err(CheckpointError::TooManyEntries);
                }
                if meta.is_dir() {
                    for e in std::fs::read_dir(&abs)? {
                        stack.push(at.join(e?.file_name()));
                    }
                    m.dirs.push((at, mode_of(&meta)));
                } else {
                    // `rm` removes a nested link, not its target.
                    if !meta.file_type().is_symlink() {
                        bytes += meta.len();
                    }
                    if bytes > cap {
                        return Err(CheckpointError::OverCap { bytes, cap });
                    }
                    m.files.push(at);
                }
            }
            covered.push(rel.clone());
            m.entries.push(CheckpointEntry::Copied(rel));
        }
        Ok(m)
    }

    /// No existing parent of `rel` may be a symlink: the copy or the restore
    /// would land somewhere else.
    fn check_parents(&self, rel: &Path) -> Result<(), CheckpointError> {
        for a in rel
            .ancestors()
            .skip(1)
            .filter(|a| !a.as_os_str().is_empty())
        {
            let p = self.path.join(a);
            if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(CheckpointError::Symlink(p));
            }
        }
        Ok(())
    }
}

fn copy_all(m: &Manifest, from: &Path, to: &Path, mode: TreeClone) -> Result<(), CheckpointError> {
    for (rel, _) in &m.dirs {
        std::fs::create_dir_all(to.join(rel))?;
    }
    let leaf = leaf_fn(mode);
    for rel in &m.files {
        let dst = to.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        leaf(&from.join(rel), &dst).map_err(other)?;
    }
    Ok(())
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode())
}

#[cfg(not(unix))]
fn mode_of(_: &std::fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn set_mode(p: &Path, mode: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match mode {
        Some(m) => std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: Option<u32>) -> std::io::Result<()> {
    Ok(())
}
