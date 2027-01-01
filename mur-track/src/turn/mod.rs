//! Per-turn tracks: a git worktree whose working tree is a clone of the
//! project working tree, *including* its uncommitted state.
//!
//! The shape is the same on every host (design spec §4.1): `.git` inside the
//! track is the usual worktree pointer file, so the object store, refs and
//! branches are shared with the project and nothing the agent commits is lost
//! when the track goes. Hosts differ only in how the working tree is cloned
//! ([`TreeClone`]).
//!
//! `diff_files` compares content, not `git status` lines: a file that was
//! already dirty when the turn began is reported only if the turn changed it
//! further, and a file the turn reverted to clean is still reported, so
//! `promote` carries that reversal into the project.

use crate::tree_path::{blocking_parent, files_below, is_real_dir};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub mod checkpoint;
mod clone;
mod occupied;
pub mod reclaim;
mod sentinel;

#[cfg(any(test, feature = "test-support"))]
pub use occupied::testing as occupancy_testing;
pub mod lane;
pub mod lane_owner;
pub mod target;
pub mod warm;

pub use clone::TreeClone;
use clone::clone_tree;
use sentinel::Sentinel;

#[cfg(test)]
mod checkpoint_tests;
#[cfg(test)]
mod occupied_tests;
#[cfg(test)]
mod reclaim_ignore_tests;
#[cfg(test)]
mod reclaim_tests;

#[cfg(test)]
mod target_tests;
#[cfg(test)]
mod tests;

/// Where tracks live, under the project root. Shared with the fleet backend
/// so one `.gitignore` line covers both.
pub const WORKTREES_DIR: &str = ".worktrees";

/// Name prefix of every runtime-created turn track. Reclaim relies on it to
/// tell a half-created turn track (no base file yet) from a hand-made
/// worktree that merely lives under `.worktrees/` (#2618).
pub const TRACK_PREFIX: &str = "turn-";

/// Written into the track's private git dir (`.git/worktrees/<name>/`), never
/// into the working tree, so it can't show up as a changed file.
const BASE_FILE: &str = "mur-turn-base.json";

/// Directory names never cloned into a track, at any depth. `.git` because
/// the pointer file replaces it; the rest because they are build output or
/// other tracks, large and regenerable.
pub const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", WORKTREES_DIR];

/// First bytes of a `CACHEDIR.TAG` file (<https://bford.info/cachedir/>).
/// Cargo writes one into every target dir, whatever `CARGO_TARGET_DIR` names
/// it, so a tagged directory is skipped like [`SKIP_DIRS`] (#2330) — unless
/// it holds a tracked file (see [`skipped_cache_dir`]).
const CACHEDIR_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Whether `dir` declares itself regenerable cache via a valid `CACHEDIR.TAG`.
///
/// Public for the reviewer eligibility check (reviewer spec §4 rule 5).
pub fn is_cache_dir(dir: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; CACHEDIR_TAG_SIGNATURE.len()];
    std::fs::File::open(dir.join("CACHEDIR.TAG"))
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok_and(|()| head == CACHEDIR_TAG_SIGNATURE)
}

/// Whether `rel` (relative to `root`) is a cache dir the track leaves out: a
/// tagged directory holding no tracked file. Project and track share one
/// index, so both sides decide alike. A tagged dir WITH tracked files is
/// cloned like any other — skipped, its files would read as deleted in the
/// track and `promote` would delete them from the project.
fn skipped_cache_dir(root: &Path, rel: &Path, tracked_dirs: &HashSet<PathBuf>) -> bool {
    !tracked_dirs.contains(rel) && is_cache_dir(&root.join(rel))
}

/// A promote that deletes at least this many files AND more than
/// [`MASS_DELETE_RATIO`] of the tracked files is refused as a gutted track,
/// not a turn's edit. The floor keeps a tiny repo's legitimate cleanup legal.
pub const MASS_DELETE_MIN: usize = 20;

/// Fraction of tracked files a single promote may delete (see
/// [`MASS_DELETE_MIN`]).
pub const MASS_DELETE_RATIO: f64 = 0.5;

/// Content fingerprint of every path that was dirty or untracked at turn
/// start, keyed by path relative to the project root. `None` = absent on disk
/// (a staged deletion).
type BaseState = BTreeMap<PathBuf, Option<String>>;

/// What [`TurnTrack::promote`] did, as paths relative to the project root.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PromoteOutcome {
    /// Now in the project with the turn's content.
    pub promoted: Vec<PathBuf>,
    /// Changed in both the project and the track since the track was
    /// created, to different content: left alone in the project (#2987).
    pub conflicts: Vec<PathBuf>,
}
/// One turn's track. Create it before the model sees the prompt, hand the
/// model [`TurnTrack::path`] as its working directory, then `diff_files` /
/// `promote` / `destroy` at turn end.
#[derive(Debug)]
pub struct TurnTrack {
    project: PathBuf,
    path: PathBuf,
    base: BaseState,
    /// `None` for a track whose sentinel predates the field.
    clone: Option<TreeClone>,
}

impl TurnTrack {
    /// Create `<project>/.worktrees/<name>` as a detached worktree and clone
    /// the project working tree into it. `project` must be the repository
    /// root; `name` is restricted to the fleet-name alphabet so it can never
    /// escape `.worktrees/`.
    pub fn create(project: &Path, name: &str, clone: TreeClone) -> Result<Self> {
        if !mur_common::fleet::valid_fleet_name(name) {
            bail!("invalid track name '{name}': use lowercase letters, digits, '-' or '_'");
        }
        let project = repo_root(project)?;
        let path = project.join(WORKTREES_DIR).join(name);
        if path.exists() {
            bail!("track already exists: {}", path.display());
        }
        ensure_excluded(&project)?;
        // The base is captured BEFORE the clone so a file the user saves
        // between the two is seen as the turn's change (and promoted back),
        // never silently dropped.
        let base = fingerprint_dirty(&project)?;
        run_git(
            &project,
            &["worktree", "add", "--detach", "--no-checkout", "-q"],
            Some(&path),
        )
        .context("git worktree add")?;
        // From here on the worktree is registered. Any failure must take it
        // back out, or it is left with no base and no owner file — invisible
        // to reclaim and piling up forever (#2618, e.g. ENOSPC mid-clone).
        let populated = (|| -> Result<()> {
            let git_dir = absolute_git_dir(&path)?;
            let project_git_dir = absolute_git_dir(&project)?;
            // The index is what makes `git status` in the track agree with
            // the project: without it every tracked file reads as
            // deleted-and-new.
            let project_index = project_git_dir.join("index");
            if project_index.exists() {
                std::fs::copy(&project_index, git_dir.join("index")).context("copy index")?;
            }
            clone_tree(&project, &path, clone)?;
            let sentinel = Sentinel {
                project: project.clone(),
                base: base.clone(),
                clone: Some(clone),
            };
            sentinel.write(&git_dir)?;
            reclaim::write_owner(
                &git_dir,
                &reclaim::Owner {
                    pid: std::process::id(),
                    released: false,
                },
            )
        })();
        // A panic inside the closure skips this cleanup on purpose: unwinding
        // through git calls is not worth guarding, and the track it leaves is
        // still found by reclaim as `Incomplete`.
        if let Err(e) = populated {
            return Err(match remove_worktree(&project, &path) {
                Ok(()) => e,
                // Callers log with `{e:#}`, so the whole chain — the original
                // failure (ENOSPC, …) included — reaches the log either way.
                Err(cleanup) => e.context(format!(
                    "and removing the half-created track {} failed too: {cleanup:#}",
                    path.display()
                )),
            });
        }
        Ok(Self {
            project,
            path,
            base,
            clone: Some(clone),
        })
    }

    /// Re-attach to a track created earlier (another process, or a turn that
    /// was kept for review).
    pub fn open(project: &Path, name: &str) -> Result<Self> {
        if !mur_common::fleet::valid_fleet_name(name) {
            bail!("invalid track name '{name}'");
        }
        let project = repo_root(project)?;
        let path = project.join(WORKTREES_DIR).join(name);
        let git_dir = absolute_git_dir(&path)?;
        let sentinel = Sentinel::read(&git_dir, &path)?;
        Ok(Self {
            project,
            path,
            base: sentinel.base,
            clone: sentinel.clone,
        })
    }

    /// The track's working tree — what the model is handed as its cwd.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The project root this track shadows.
    pub fn project(&self) -> &Path {
        &self.project
    }

    /// A path inside the track, mapped back to where it will land in the
    /// project. Paths outside the track are returned unchanged.
    pub fn display_path(&self, p: &Path) -> PathBuf {
        match p.strip_prefix(&self.path) {
            Ok(rel) => self.project.join(rel),
            Err(_) => p.to_path_buf(),
        }
    }

    /// Files the turn changed, relative to the project root. Content-based:
    /// pre-existing dirt is excluded, a change that reverts to clean is not.
    pub fn diff_files(&self) -> Result<Vec<PathBuf>> {
        let now = fingerprint_dirty(&self.path)?;
        let mut out = Vec::new();
        for (rel, hash) in &now {
            if self.base.get(rel) != Some(hash) {
                out.push(rel.clone());
            }
        }
        for (rel, base_hash) in &self.base {
            if !now.contains_key(rel) {
                // Clean in the track now. Changed by the turn unless it is
                // byte-identical to what the base recorded.
                let current = fingerprint_at(&self.path, rel)?;
                if &current != base_hash {
                    out.push(rel.clone());
                }
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Copy the turn's changes over the project working tree; deletions
    /// propagate. `.git` is untouched: commits are already in the shared store.
    ///
    /// A file the project changed after the track was created is never
    /// overwritten (#2987): if the project already holds the track's
    /// content it counts as promoted, otherwise it is a conflict — the
    /// project keeps its bytes and the caller must keep the track.
    ///
    /// Refuses (the track stays on disk) when the track is no longer a turn
    /// track or looks gutted — see [`Self::check_promotable`].
    pub fn promote(&self) -> Result<PromoteOutcome> {
        let files = self.diff_files()?;
        self.check_promotable(&files)?;
        // Before the first write: a copy that fails later has already removed
        // the project's file.
        for rel in &files {
            if blocking_parent(&self.path, rel).is_none() {
                check_copyable(&self.path.join(rel))?;
            }
        }
        let project_dirty = fingerprint_dirty(&self.project)?;
        let mut out = PromoteOutcome::default();
        // Clean at create: changed iff it is dirty now.
        let moved = |rel: &Path, now: &Option<String>| match self.base.get(rel) {
            Some(base) => now != base,
            None => project_dirty.contains_key(rel),
        };
        let turn_files: HashSet<PathBuf> = files.iter().cloned().collect();
        for rel in files {
            let src = self.path.join(&rel);
            let dst = self.project.join(&rel);
            // Sorted, so a parent comes first. The project kept what it has
            // there, and that need not be a directory.
            if out.conflicts.iter().any(|c| rel.starts_with(c)) {
                out.conflicts.push(rel);
                continue;
            }
            let wanted = fingerprint_at(&self.path, &rel)?;
            // Never through a symlink: that can write or delete outside the
            // project.
            if blocking_parent(&self.project, &rel).is_some() {
                if wanted.is_none() {
                    out.promoted.push(rel);
                } else {
                    out.conflicts.push(rel);
                }
                continue;
            }
            let project_now = fingerprint_at(&self.project, &rel)?;
            if moved(&rel, &project_now) {
                if project_now == wanted {
                    out.promoted.push(rel);
                } else {
                    out.conflicts.push(rel);
                }
                continue;
            }
            // Replacing a directory removes all of it, so all of it has to be
            // what the turn saw: not an ignored file, not a newer edit.
            if is_real_dir(&dst) {
                let mut keep = false;
                for file in files_below(&self.project, &rel)? {
                    if !turn_files.contains(&file)
                        || moved(&file, &fingerprint_at(&self.project, &file)?)
                    {
                        keep = true;
                        break;
                    }
                }
                if keep {
                    out.conflicts.push(rel);
                    continue;
                }
            }
            match wanted {
                Some(_) => {
                    if let Some(parent) = dst.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    // Replace, don't write-through: a symlink in the project
                    // must not have the track's bytes poured into its target.
                    if std::fs::symlink_metadata(&dst).is_ok() {
                        remove_any(&dst)?;
                    }
                    copy_entry(&src, &dst)?;
                }
                None => {
                    if std::fs::symlink_metadata(&dst).is_ok() {
                        remove_any(&dst)?;
                    }
                }
            }
            out.promoted.push(rel);
        }
        Ok(out)
    }

    /// Refuse to promote a track that something else removed or emptied
    /// while the turn ran. Without this, an emptied working tree reads as
    /// "the turn deleted every tracked file" and the deletions are poured
    /// into the project.
    pub fn check_promotable(&self, files: &[PathBuf]) -> Result<()> {
        if !self.path.join(".git").is_file() {
            bail!(
                "track {} has no .git pointer: removed while the turn ran?",
                self.path.display()
            );
        }
        // Without its own git dir, git in the track resolves to the project
        // repo and every answer is about the wrong tree.
        let git_dir = absolute_git_dir(&self.path)?;
        if !git_dir.join(BASE_FILE).is_file() {
            bail!(
                "track {} resolves to {}, not its own turn git dir",
                self.path.display(),
                git_dir.display()
            );
        }
        let deleted = files
            .iter()
            .filter(|rel| {
                blocking_parent(&self.path, rel).is_some()
                    || std::fs::symlink_metadata(self.path.join(rel)).is_err()
            })
            .count();
        if deleted < MASS_DELETE_MIN {
            return Ok(());
        }
        let tracked = tracked_file_count(&self.path)?;
        if deleted as f64 > tracked as f64 * MASS_DELETE_RATIO {
            bail!(
                "refusing to promote {deleted} deletions of {tracked} tracked files from {}: track looks emptied, not edited",
                self.path.display()
            );
        }
        Ok(())
    }

    /// Give the track up without destroying it (a kept or undestroyable
    /// track): from now on [`reclaim::stale_tracks`] may take it once the
    /// grace period passes, even while this process lives on.
    pub fn release(&self) -> Result<()> {
        // Found through the project: a gutted track may have lost its `.git`
        // pointer, and git inside it would then answer for the project.
        let name = self.path.file_name().context("track path has no name")?;
        let git_dir = common_git_dir(&self.project)?.join("worktrees").join(name);
        if !git_dir.join(BASE_FILE).is_file() {
            bail!("no turn git dir for {}", self.path.display());
        }
        reclaim::write_owner(
            &git_dir,
            &reclaim::Owner {
                pid: std::process::id(),
                released: true,
            },
        )
    }

    /// Whether the turn that owns this track is still running: not released,
    /// and its runtime is alive.
    pub fn is_open(&self) -> bool {
        let Some(name) = self.path.file_name() else {
            return false;
        };
        common_git_dir(&self.project)
            .ok()
            .and_then(|d| reclaim::read_owner(&d.join("worktrees").join(name)))
            .is_some_and(|o| !o.released && mur_common::lock_file::pid_alive(o.pid))
    }

    /// Remove the worktree and its registration. Branches and commits made
    /// in the track survive; a detached-HEAD commit without a branch does not
    /// (its reflog lives in the worktree's git dir).
    pub fn destroy(self) -> Result<()> {
        remove_worktree(&self.project, &self.path)
    }
}

/// Remove the worktree at `path` and its registration. If git refuses (the
/// dir may already be gone, or be half-populated), delete the dir and prune
/// so the name can be reused.
fn remove_worktree(project: &Path, path: &Path) -> Result<()> {
    let removed = run_git(project, &["worktree", "remove", "--force"], Some(path));
    if removed.is_err() {
        if path.exists() {
            std::fs::remove_dir_all(path)?;
        }
        run_git(project, &["worktree", "prune"], None).context("git worktree prune")?;
    }
    Ok(())
}

/// Make git ignore `.worktrees/` for this repository without touching the
/// user's `.gitignore`: `.git/info/exclude` is repo-local and never
/// committed. Idempotent.
fn ensure_excluded(project: &Path) -> Result<()> {
    let info = absolute_git_dir(project)?.join("info");
    let exclude = info.join("exclude");
    let line = format!("/{WORKTREES_DIR}/");
    let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == line) {
        return Ok(());
    }
    std::fs::create_dir_all(&info)?;
    let mut text = existing;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&line);
    text.push('\n');
    std::fs::write(&exclude, text).context("write .git/info/exclude")?;
    Ok(())
}

/// `std::fs::canonicalize` minus the Windows verbatim prefix. On Windows the
/// std call yields `\\?\C:\...`; git refuses that shape (`could not create
/// leading directories of '//?/C:/...'`) and the shell never shows it to the
/// model, so every path a track hands out or compares goes through here.
/// Elsewhere it is exactly `std::fs::canonicalize`.
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(strip_verbatim)
}

/// Drop a Windows `\\?\` verbatim prefix so canonical paths from different
/// sources compare equal; identity elsewhere.
#[cfg(windows)]
pub fn strip_verbatim(p: PathBuf) -> PathBuf {
    use std::path::Prefix;
    let mut comps = p.components();
    let Some(Component::Prefix(pre)) = comps.next() else {
        return p;
    };
    let head = match pre.kind() {
        Prefix::VerbatimDisk(d) => format!("{}:\\", d as char),
        Prefix::VerbatimUNC(server, share) => format!(
            "\\\\{}\\{}\\",
            server.to_string_lossy(),
            share.to_string_lossy()
        ),
        _ => return p,
    };
    let mut out = PathBuf::from(head);
    for c in comps {
        if let Component::Normal(n) = c {
            out.push(n);
        }
    }
    out
}

/// See the Windows variant; identity on every other platform.
#[cfg(not(windows))]
pub fn strip_verbatim(p: PathBuf) -> PathBuf {
    p
}

/// Canonical `(toplevel, dir)` for `dir`: the work tree git actually answers
/// for, and `dir` itself. They differ when `dir` is not a root — including
/// when `dir` is no repository at all but sits inside one, since git then
/// silently answers for the enclosing repo. Callers must compare the pair.
pub(super) fn git_toplevel(dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .output()
        .context("spawn git rev-parse")?;
    if !out.status.success() {
        bail!("not a git repository: {}", dir.display());
    }
    let top = PathBuf::from(String::from_utf8(out.stdout)?.trim());
    let top = canonicalize(&top).unwrap_or(top);
    let dir = canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    Ok((top, dir))
}

/// Canonical repository root of `dir`, or an error naming the problem.
fn repo_root(dir: &Path) -> Result<PathBuf> {
    let (top, dir) = git_toplevel(dir)?;
    if top != dir {
        bail!(
            "turn tracks are created at the repository root ({}), not {}",
            top.display(),
            dir.display()
        );
    }
    Ok(top)
}

pub(super) fn absolute_git_dir(worktree: &Path) -> Result<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(worktree)
        .output()
        .context("spawn git rev-parse --absolute-git-dir")?;
    if !out.status.success() {
        bail!(
            "not a git worktree: {} ({})",
            worktree.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(PathBuf::from(String::from_utf8(out.stdout)?.trim()))
}

/// The repository's shared git dir — where `worktrees/<name>` admin dirs
/// live, even when `dir` is itself a linked worktree.
pub(super) fn common_git_dir(dir: &Path) -> Result<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .current_dir(dir)
        .output()
        .context("spawn git rev-parse --git-common-dir")?;
    if !out.status.success() {
        bail!(
            "not a git repository: {} ({})",
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(PathBuf::from(String::from_utf8(out.stdout)?.trim()))
}

pub(super) fn run_git(cwd: &Path, args: &[&str], path_arg: Option<&Path>) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.args(args).current_dir(cwd);
    if let Some(p) = path_arg {
        cmd.arg(p);
    }
    let out = cmd
        .output()
        .with_context(|| format!("spawn git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Files in the index of the worktree at `root` (`git ls-files`).
fn tracked_file_count(root: &Path) -> Result<usize> {
    Ok(tracked_files(root)?.count())
}

/// Every directory (relative to `root`) that holds at least one tracked file.
fn tracked_dirs(root: &Path) -> Result<HashSet<PathBuf>> {
    let mut dirs = HashSet::new();
    for f in tracked_files(root)? {
        for a in Path::new(&f).ancestors().skip(1) {
            if a.as_os_str().is_empty() || !dirs.insert(a.to_path_buf()) {
                break;
            }
        }
    }
    Ok(dirs)
}

/// Paths in the index of the worktree at `root`, `/`-separated as git prints
/// them.
fn tracked_files(root: &Path) -> Result<impl Iterator<Item = String>> {
    let out = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output()
        .context("spawn git ls-files")?;
    if !out.status.success() {
        bail!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let names: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .map(|e| String::from_utf8_lossy(e).into_owned())
        .collect();
    Ok(names.into_iter())
}

/// Every path `git status` considers dirty or untracked under `root`, with
/// its content fingerprint. Ignored files are invisible by construction, so
/// build output never counts as a change.
fn fingerprint_dirty(root: &Path) -> Result<BaseState> {
    let out = Command::new("git")
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ])
        .current_dir(root)
        .output()
        .context("spawn git status")?;
    if !out.status.success() {
        bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let tracked = tracked_dirs(root)?;
    let mut state = BaseState::new();
    for entry in out.stdout.split(|b| *b == 0) {
        // `XY path` — two status columns, a space, then the path.
        if entry.len() < 4 {
            continue;
        }
        let rel = PathBuf::from(String::from_utf8_lossy(&entry[3..]).into_owned());
        if rel.components().any(|c| matches!(c, Component::ParentDir)) {
            continue;
        }
        // Never cloned, so never part of the turn: a project that does not
        // ignore `target/` would otherwise look like the turn deleted it.
        if rel.components().any(|c| match c {
            Component::Normal(n) => SKIP_DIRS.iter().any(|s| n == *s),
            _ => false,
        }) || rel
            .ancestors()
            .skip(1)
            .any(|a| !a.as_os_str().is_empty() && skipped_cache_dir(root, a, &tracked))
        {
            continue;
        }
        let hash = fingerprint_at(root, &rel)?;
        state.insert(rel, hash);
    }
    Ok(state)
}

/// [`fingerprint_path`] of `rel` in the tree at `root`; `None` below a parent
/// that is not a directory.
fn fingerprint_at(root: &Path, rel: &Path) -> Result<Option<String>> {
    if blocking_parent(root, rel).is_some() {
        return Ok(None);
    }
    fingerprint_path(&root.join(rel))
}

/// SHA-256 of a file's bytes (or a symlink's target); `None` when absent.
fn fingerprint_path(p: &Path) -> Result<Option<String>> {
    let meta = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat {}", p.display())),
    };
    let mut h = Sha256::new();
    if meta.file_type().is_symlink() {
        h.update(b"link:");
        h.update(std::fs::read_link(p)?.as_os_str().as_encoded_bytes());
    } else if meta.is_dir() {
        // `--untracked-files=all` never lists directories; be safe anyway.
        h.update(b"dir");
    } else {
        h.update(std::fs::read(p).with_context(|| format!("read {}", p.display()))?);
    }
    Ok(Some(format!("{:x}", h.finalize())))
}

/// Refuse what [`copy_entry`] cannot reproduce. A missing `from` is a deletion.
fn check_copyable(from: &Path) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(from) else {
        return Ok(());
    };
    let kind = meta.file_type();
    if kind.is_symlink() {
        #[cfg(not(unix))]
        bail!("symlinks in a turn track are unsupported on this platform");
    } else if kind.is_dir() {
        // git does not list what is inside one, so it would arrive empty.
        if std::fs::symlink_metadata(from.join(".git")).is_ok() {
            bail!(
                "{} is a nested git repository; it cannot be promoted",
                from.display()
            );
        }
    } else if !kind.is_file() {
        bail!("{} is not a regular file", from.display());
    }
    Ok(())
}

/// Copy one entry, preserving symlinks as symlinks. A directory is only
/// created: the files in it are entries of their own.
fn copy_entry(from: &Path, to: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        #[cfg(unix)]
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
            .with_context(|| format!("symlink {}", to.display()))?;
        #[cfg(not(unix))]
        bail!("symlinks in a turn track are unsupported on this platform");
    } else if meta.is_dir() {
        std::fs::create_dir(to).with_context(|| format!("create {}", to.display()))?;
    } else {
        std::fs::copy(from, to).with_context(|| format!("copy {}", from.display()))?;
    }
    Ok(())
}

fn remove_any(p: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(p)?;
    if meta.is_dir() {
        std::fs::remove_dir_all(p)?;
    } else {
        std::fs::remove_file(p)?;
    }
    Ok(())
}
