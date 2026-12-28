//! Per-release checkpoints (reviewer spec §6): a copy of exactly the paths a
//! released call may delete, kept in the track's private git dir so it never
//! shows up as a changed file and goes away with the track.

use super::clone::leaf_fn;
use super::{BASE_FILE, TreeClone, TurnTrack, common_git_dir, remove_any};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const CHECKPOINT_DIR: &str = "hitl-checkpoints";
/// A checkpoint of more entries than this is refused like one over the byte
/// cap, so a huge tree of tiny files cannot stall the gate.
pub const MAX_CHECKPOINT_ENTRIES: u64 = 200_000;

/// How many changed paths an error names before it only counts them.
const MAX_CHANGED_SHOWN: usize = 10;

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
    /// The turn undo would skip this project file, so the delete could not be
    /// undone once the turn is over. Track-relative, with the reason.
    NotUndoable(PathBuf, String),
    /// Written after the checkpoint; a restore would lose it. Track-relative.
    Changed(Vec<PathBuf>),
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
            Self::NotUndoable(p, why) => {
                write!(f, "the turn undo cannot restore {}: {why}", p.display())
            }
            Self::Changed(paths) => {
                write!(f, "changed since the release:")?;
                for p in paths.iter().take(MAX_CHANGED_SHOWN) {
                    write!(f, " {:?}", p.display().to_string())?;
                }
                match paths.len().saturating_sub(MAX_CHANGED_SHOWN) {
                    0 => Ok(()),
                    more => write!(f, " and {more} more"),
                }
            }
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

    /// Put every path copied under `id` back as it was. Content written there
    /// since the checkpoint is refused as [`CheckpointError::Changed`] unless
    /// `force`. All or nothing: a restore that fails puts back what was there,
    /// and the checkpoint is kept, so it can be retried.
    pub fn restore(&self, id: &str, force: bool) -> Result<(), CheckpointError> {
        let mode = self.clone.ok_or(CheckpointError::Unsupported)?;
        let dir = self.checkpoint_path(id)?;
        let m: Manifest = serde_json::from_slice(&std::fs::read(dir.join(MANIFEST))?)
            .map_err(std::io::Error::from)?;
        let files = dir.join(FILES);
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
        if !force {
            let changed = self.changed_since(&m, &copied, &files)?;
            if !changed.is_empty() {
                return Err(CheckpointError::Changed(changed));
            }
        }
        // Beside the track, so moving there is a rename on one filesystem.
        let name = format!(".undo-{id}-{}", uuid::Uuid::now_v7());
        let aside = self.path.with_file_name(name);
        std::fs::create_dir(&aside)?;
        let mut moved = Vec::new();
        let done = (|| -> Result<(), CheckpointError> {
            for rel in &copied {
                let dst = self.path.join(rel);
                if std::fs::symlink_metadata(&dst).is_ok() {
                    move_to(&dst, &aside.join(rel))?;
                }
                moved.push(*rel);
            }
            copy_all(&m, &files, &self.path, mode)?;
            // Children first: a parent may lose its write bit.
            for (rel, bits) in m.dirs.iter().rev() {
                set_mode(&self.path.join(rel), *bits)?;
            }
            Ok(())
        })();
        if let Err(e) = done {
            if let Err(back) = self.put_back(&moved, &aside) {
                return Err(CheckpointError::Io(std::io::Error::other(format!(
                    "{e}; the content that was there could not be put back ({back}) and is in {}",
                    aside.display()
                ))));
            }
            let _ = std::fs::remove_dir_all(&aside);
            return Err(e);
        }
        let _ = std::fs::remove_dir_all(&aside);
        Ok(())
    }

    fn put_back(&self, moved: &[&PathBuf], aside: &Path) -> Result<(), CheckpointError> {
        for rel in moved {
            let dst = self.path.join(rel);
            if std::fs::symlink_metadata(&dst).is_ok() {
                remove_any(&dst).map_err(other)?;
            }
            let was = aside.join(rel);
            if std::fs::symlink_metadata(&was).is_ok() {
                move_to(&was, &dst)?;
            }
        }
        Ok(())
    }

    /// What is under `copied` now and is not in the checkpoint as it stands.
    /// A path the call deleted has nothing to lose and is not listed.
    fn changed_since(
        &self,
        m: &Manifest,
        copied: &[&PathBuf],
        files: &Path,
    ) -> Result<Vec<PathBuf>, CheckpointError> {
        let known_dirs: HashSet<&PathBuf> = m.dirs.iter().map(|(p, _)| p).collect();
        let known_files: HashSet<&PathBuf> = m.files.iter().collect();
        let mut out = Vec::new();
        let mut stack: Vec<PathBuf> = copied.iter().map(|p| (*p).clone()).collect();
        while let Some(at) = stack.pop() {
            let abs = self.path.join(&at);
            let meta = match std::fs::symlink_metadata(&abs) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let same = if meta.is_dir() {
                for e in std::fs::read_dir(&abs)? {
                    stack.push(at.join(e?.file_name()));
                }
                known_dirs.contains(&at)
            } else {
                known_files.contains(&at) && same_leaf(&abs, &meta, &files.join(&at))?
            };
            if !same {
                out.push(at);
            }
        }
        out.sort();
        Ok(out)
    }

    /// Where the files copied under `id` are; `None` when there are none.
    pub fn checkpoint_files(&self, id: &str) -> Option<PathBuf> {
        let files = self.checkpoint_path(id).ok()?.join(FILES);
        files.is_dir().then_some(files)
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
        // The checkpoint goes away with the track. From then on only the turn
        // undo is left, and it saves the project's copy, not the track's.
        for rel in &m.files {
            if let Some(why) =
                crate::undo::unsaved_reason(&self.project.join(rel)).map_err(other)?
            {
                return Err(CheckpointError::NotUndoable(rel.clone(), why));
            }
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

fn move_to(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(from, to)
}

/// Whether the file or symlink `now` still is what `saved` holds.
fn same_leaf(now: &Path, meta: &std::fs::Metadata, saved: &Path) -> std::io::Result<bool> {
    let was = std::fs::symlink_metadata(saved)?;
    if meta.file_type() != was.file_type() {
        return Ok(false);
    }
    if meta.file_type().is_symlink() {
        return Ok(std::fs::read_link(now)? == std::fs::read_link(saved)?);
    }
    if meta.len() != was.len() {
        return Ok(false);
    }
    let mut a = std::io::BufReader::new(std::fs::File::open(now)?).bytes();
    let mut b = std::io::BufReader::new(std::fs::File::open(saved)?).bytes();
    loop {
        match (a.next().transpose()?, b.next().transpose()?) {
            (None, None) => return Ok(true),
            (x, y) if x != y => return Ok(false),
            _ => {}
        }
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
