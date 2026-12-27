//! Reclaiming turn tracks nobody will close (#2152).
//!
//! A track normally goes away when its turn closes it. Three paths leave one
//! behind: a refused promote (`kept`), a promote whose `destroy` failed, and a
//! runtime that died mid-turn. Nothing used to come back for them, so they
//! piled up under `.worktrees/`.
//!
//! Ownership is recorded in the track's private git dir (never the working
//! tree, so it can't show up as a changed file): the pid of the process that
//! opened it, and whether that process has let it go. A track is reclaimable
//! only when its owner is dead or released it AND it has been quiet for the
//! grace period. A track another live process still owns is never touched —
//! that is how a concurrent session on the same project stays safe.
//! Neither is a track some live process is standing in (its working
//! directory is inside it), whatever the files say (#2639). That check is
//! best-effort: see `occupied` for what it cannot see and why an
//! unreadable process table keeps every track.
//!
//! Reclaiming saves the track's whole diff as a patch first and removes the
//! worktree only when that write succeeded, so the only copy of a turn's
//! edits is never the thing deleted.

use super::{BASE_FILE, TRACK_PREFIX, WORKTREES_DIR, common_git_dir, run_git};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// Ownership record, beside [`BASE_FILE`] in the track's git dir.
pub(super) const OWNER_FILE: &str = "mur-turn-owner.json";

/// Tracks written before owner files existed have no pid to ask, so they are
/// only reclaimed once older than this — far beyond any real turn.
pub const LEGACY_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Scratch index used to stage the whole track for the patch.
const PATCH_INDEX: &str = "mur-reclaim-index";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Owner {
    pub pid: u32,
    #[serde(default)]
    pub released: bool,
}

pub(super) fn write_owner(git_dir: &Path, owner: &Owner) -> Result<()> {
    let path = git_dir.join(OWNER_FILE);
    let tmp = git_dir.join(format!("{OWNER_FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(owner)?).context("write turn owner")?;
    std::fs::rename(&tmp, &path).context("commit turn owner")?;
    Ok(())
}

pub(super) fn read_owner(git_dir: &Path) -> Option<Owner> {
    serde_json::from_slice(&std::fs::read(git_dir.join(OWNER_FILE)).ok()?).ok()
}

/// Why a track was judged reclaimable — logged, and useful in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    /// Its owner closed it (kept, or promoted but not destroyed).
    Released,
    /// Its owner process is gone (crash, kill, restart).
    OwnerDead,
    /// No owner file: written by an older runtime, older than [`LEGACY_GRACE`].
    Legacy,
    /// A `turn-*` worktree with neither base nor owner file: its creation
    /// failed after `git worktree add` (#2618). Idle longer than [`LEGACY_GRACE`].
    Incomplete,
}

/// A turn track nobody owns any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleTrack {
    pub name: String,
    pub path: PathBuf,
    /// The track's private git dir (`<common>/worktrees/<name>`).
    pub git_dir: PathBuf,
    pub reason: StaleReason,
}

pub use super::occupied::OpaqueProcess;

/// What [`survey`] found under `<project>/.worktrees/`.
#[derive(Debug, Default)]
pub struct Survey {
    /// Tracks safe to reclaim now.
    pub stale: Vec<StaleTrack>,
    /// Tracks that met every rule but were kept because the process scan
    /// was incomplete: some process that may be ours could not be
    /// inspected, so it might be standing in any of them (#2723). Empty
    /// when the scan saw everything.
    pub blocked: Vec<StaleTrack>,
    /// The processes that refused inspection and may be ours (they run as
    /// us, or their owner could not be read), and so made the scan
    /// incomplete.
    pub opaque: Vec<OpaqueProcess>,
    /// The process list, or some process in it, could not be read at all.
    /// Independent of `opaque`: a scan can fail on both counts at once.
    pub scan_failed: bool,
    /// The processes [`survey_ignoring`] was told to ignore, as this scan
    /// saw them (pid and token). Hand them to [`reclaim_ignoring`] so
    /// the rescan before each delete excuses these very processes and no
    /// later holder of the same pid.
    pub vouched: Vec<OpaqueProcess>,
}

/// Every turn track under `<project>/.worktrees/` that is safe to reclaim.
/// [`survey`] says the same, plus what an incomplete scan made it keep.
pub fn stale_tracks(project: &Path, grace: Duration) -> Result<Vec<StaleTrack>> {
    survey(project, grace).map(|s| s.stale)
}

/// Which turn tracks under `<project>/.worktrees/` are safe to reclaim, and
/// which would be but for a process scan that could not see everything.
///
/// A directory counts as a turn track only when git has it registered as a
/// worktree of `project` and its git dir holds the turn base file — or, for a
/// half-created track, its name carries [`TRACK_PREFIX`], it has neither
/// base nor owner file, and it holds no commits of its own. Fleet worktrees
/// and stray dirs are never candidates, and neither is a track that is a
/// live process's working directory. The git dir is located
/// through the project, not through the track's `.git` pointer: a gutted
/// track may have lost that pointer, and git run inside it would then answer
/// for the project repo.
pub fn survey(project: &Path, grace: Duration) -> Result<Survey> {
    survey_ignoring(project, grace, &[])
}

/// [`survey`], except the opaque processes in `ignore` — ones the user
/// vouched are in none of these tracks — no longer make the scan
/// incomplete (#2723). Every other process is still checked, a read
/// failure still keeps everything, and a pid that did not refuse
/// inspection in this very scan is an error rather than silently
/// accepted — even when there is nothing to reclaim: the user must be
/// excusing what they were shown.
pub fn survey_ignoring(project: &Path, grace: Duration, ignore: &[Vouch]) -> Result<Survey> {
    let root = project.join(WORKTREES_DIR);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return nothing_to_survey(ignore);
    };
    let admin = common_git_dir(project)?.join("worktrees");
    let now = SystemTime::now();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        let git_dir = admin.join(&name);
        if !registered_at(&git_dir, &path) {
            continue;
        }
        let verdict = if git_dir.join(BASE_FILE).is_file() {
            judge(&git_dir, now, grace)
        } else if is_incomplete(&name, &git_dir) {
            judge_incomplete(&git_dir, now, grace)
        } else {
            None
        };
        if let Some(reason) = verdict {
            out.push(StaleTrack {
                name,
                path,
                git_dir,
                reason,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    if out.is_empty() {
        return nothing_to_survey(ignore);
    }
    let mut scan = super::occupied::scan();
    let vouched = vouch(&scan, ignore)?;
    super::occupied::excuse(&mut scan, &vouched);
    if !scan.complete {
        // A blind scan shields every track; say so instead of reporting
        // nothing to do. One blamed on no process still failed somewhere.
        let scan_failed = scan.failed || scan.opaque.is_empty();
        return Ok(Survey {
            stale: Vec::new(),
            blocked: out,
            opaque: scan.opaque,
            scan_failed,
            vouched,
        });
    }
    out.retain(|t| !super::occupied::shields(&t.path, &scan));
    Ok(Survey {
        stale: out,
        vouched,
        ..Survey::default()
    })
}

/// No track to judge: still refuse an `ignore` pid the scan does not list,
/// so a typo is never silently accepted (review on #2727).
fn nothing_to_survey(ignore: &[Vouch]) -> Result<Survey> {
    if !ignore.is_empty() {
        vouch(&super::occupied::scan(), ignore)?;
    }
    Ok(Survey::default())
}

/// One `--ignore-opaque` vouch: a pid and the token the blocked report
/// printed next to it, written `<pid>:<token>`. The token names the very
/// process the user was shown, so if that one exits and another takes its
/// pid before the rerun, the vouch is refused rather than moved onto the
/// newcomer (review on #2727).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vouch {
    pub pid: u32,
    pub token: String,
}

impl std::fmt::Display for Vouch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.pid, self.token)
    }
}

impl std::str::FromStr for Vouch {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (pid, token) = s.split_once(':').with_context(|| {
            format!(
                "`{s}` is not <pid>:<token>; copy the pid and token prune printed \
                 for the process"
            )
        })?;
        let pid = pid
            .parse()
            .with_context(|| format!("`{pid}` in `{s}` is not a pid"))?;
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("`{token}` in `{s}` is not a token prune printed");
        }
        Ok(Self {
            pid,
            token: token.to_ascii_lowercase(),
        })
    }
}

impl OpaqueProcess {
    /// The vouch for this process, if it has a token to bind one to.
    pub fn vouch(&self) -> Option<Vouch> {
        let token = self.token.clone()?;
        Some(Vouch {
            pid: self.pid,
            token,
        })
    }
}

/// The processes in `scan` the user's `ignore` vouches name. Each must be
/// one that refused inspection in this scan, under the very token the
/// report showed: a different token at that pid is another process, which
/// the user never saw, and a process with no token cannot be told from a
/// later one at its pid, so neither is accepted.
fn vouch(scan: &super::occupied::Scan, ignore: &[Vouch]) -> Result<Vec<OpaqueProcess>> {
    ignore
        .iter()
        .map(|v| {
            let pid = v.pid;
            let Some(p) = scan.opaque.iter().find(|p| p.pid == pid) else {
                bail!(
                    "pid {pid} is not one of the processes that refused inspection in \
                     this scan (it may have exited); run prune again without it"
                );
            };
            match &p.token {
                None => bail!(
                    "pid {pid} would not say which process it is, so a later process \
                     reusing its pid could not be told apart; it cannot be ignored"
                ),
                Some(t) if *t != v.token => bail!(
                    "pid {pid} now belongs to a different process than the one prune \
                     reported (token {}, not {}); run prune again and check it",
                    t,
                    v.token
                ),
                Some(_) => Ok(p.clone()),
            }
        })
        .collect()
}

/// Does git's admin dir `git_dir` belong to the worktree at `path`? Guards
/// against a name collision where git suffixed the admin dir.
fn registered_at(git_dir: &Path, path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(git_dir.join("gitdir")) else {
        return false;
    };
    let recorded = PathBuf::from(raw.trim());
    let canon = |p: &Path| super::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let expected = path.join(".git");
    recorded == expected || canon(&recorded) == canon(&expected)
}

fn judge(git_dir: &Path, now: SystemTime, grace: Duration) -> Option<StaleReason> {
    let (reason, stamp, wait) = match read_owner(git_dir) {
        Some(o) if o.released => (StaleReason::Released, OWNER_FILE, grace),
        Some(o) if !mur_common::lock_file::pid_alive(o.pid) => {
            (StaleReason::OwnerDead, OWNER_FILE, grace)
        }
        Some(_) => return None,
        None => (StaleReason::Legacy, BASE_FILE, grace.max(LEGACY_GRACE)),
    };
    let modified = std::fs::metadata(git_dir.join(stamp))
        .and_then(|m| m.modified())
        .ok()?;
    // A clock that went backwards reads as "just now": wait, don't delete.
    let age = now.duration_since(modified).unwrap_or_default();
    (age >= wait).then_some(reason)
}

/// A half-created turn track: turn-track name, but neither the base nor the
/// owner file that [`super::TurnTrack::create`] writes last. The name gate
/// keeps hand-made worktrees under `.worktrees/` (`fix-1234`, fleet
/// worktrees) out of reach.
///
/// The name alone is not proof: a fleet or hand-made worktree may be called
/// `turn-…` too, and may carry commits. The patch only salvages uncommitted
/// changes, so a track is incomplete only once it provably has no commits of
/// its own — see [`has_no_own_commits`].
fn is_incomplete(name: &str, git_dir: &Path) -> bool {
    name.starts_with(TRACK_PREFIX)
        && !git_dir.join(BASE_FILE).exists()
        && !git_dir.join(OWNER_FILE).exists()
        && has_no_own_commits(git_dir)
}

/// Does the worktree behind `git_dir` hold no commits that removing it would
/// orphan? Yes when either check finds nothing beyond a known commit:
///
/// - its HEAD is reachable from a branch, tag or remote ref (not `--all`:
///   that includes every worktree's HEAD, this one among them, and would
///   always answer yes);
/// - its HEAD adds nothing to the commit it was created at, read from the
///   first entry of its own HEAD reflog. This covers a track created while
///   the project sat on a detached HEAD (rebase, bisect), or from a branch
///   deleted since (squash-merged) — both unreachable, yet commit-free.
///
/// Any git failure, or a missing or unreadable reflog, answers no, so the
/// track is kept.
fn has_no_own_commits(git_dir: &Path) -> bool {
    let head_beyond = |exclude: &[&str]| {
        Command::new("git")
            .arg("--git-dir")
            .arg(git_dir)
            .args(["rev-list", "-n1", "HEAD", "--not"])
            .args(exclude)
            .output()
            .is_ok_and(|o| o.status.success() && o.stdout.trim_ascii().is_empty())
    };
    head_beyond(&["--branches", "--tags", "--remotes"])
        || creation_commit(git_dir).is_some_and(|oid| head_beyond(&[&oid]))
}

/// The commit `git worktree add` checked out: the new-oid field of the first
/// line of the worktree's own `logs/HEAD`.
///
/// That line is only the creation entry while its old-oid field is all
/// zeros. Once `git gc` / `git reflog expire` prunes the head of the log, the
/// first surviving line is merely the oldest one left — trusting it could
/// call a track's own commits "nothing beyond creation". So `None` unless
/// the old oid is the null oid and both oids are full hex: unknown history
/// keeps the track.
fn creation_commit(git_dir: &Path) -> Option<String> {
    let log = std::fs::read_to_string(git_dir.join("logs").join("HEAD")).ok()?;
    let mut fields = log.lines().next()?.split(' ');
    let (old, new) = (fields.next()?, fields.next()?);
    let is_oid = |s: &str| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit());
    let created = is_oid(old) && old.bytes().all(|b| b == b'0') && is_oid(new);
    created.then(|| new.to_owned())
}

/// Files in a worktree's admin dir that git rewrites as the track is used:
/// staging or checkout rewrites `index`, a commit, switch or reset moves
/// `HEAD` and appends to `logs/HEAD`.
pub(super) const ACTIVITY_FILES: &[&str] = &["index", "HEAD", "logs/HEAD"];

/// Age an incomplete track by its last activity: the newest mtime among its
/// `gitdir` file (written once by `git worktree add`, so it stands for the
/// creation time) and [`ACTIVITY_FILES`]. Creation time alone would reclaim
/// an old track that is still being worked in (#2639). Missing activity
/// files are skipped — a track that failed before its index was copied has
/// no `index` — but a missing `gitdir` keeps the track.
///
/// Waits at least [`LEGACY_GRACE`]: a create still in progress looks exactly
/// like this, and no clone runs anywhere near that long.
fn judge_incomplete(git_dir: &Path, now: SystemTime, grace: Duration) -> Option<StaleReason> {
    let mtime = |f: &str| std::fs::metadata(git_dir.join(f)).and_then(|m| m.modified());
    let created = mtime("gitdir").ok()?;
    let last = ACTIVITY_FILES
        .iter()
        .filter_map(|f| mtime(f).ok())
        .fold(created, SystemTime::max);
    let idle = now.duration_since(last).unwrap_or_default();
    (idle >= grace.max(LEGACY_GRACE)).then_some(StaleReason::Incomplete)
}

/// Save `track`'s diff against its HEAD, then remove the worktree and its
/// registration. Added and modified files go to `patch` (`git apply`-able);
/// deleted paths are listed one per line in [`deleted_list`]`(patch)` —
/// their bytes are in the commit already, and a gutted track would otherwise
/// produce a patch the size of the repo. An empty diff still writes an
/// (empty) patch, so the caller can always say where the track went.
///
/// `patch` is the preferred destination, never overwritten: if it (or its
/// deleted-list) already holds an earlier salvage, a `-2`, `-3`, … suffix is
/// reserved instead. Returns the path actually written.
pub fn reclaim(project: &Path, track: &StaleTrack, patch: &Path) -> Result<PathBuf> {
    reclaim_ignoring(project, track, patch, &[])
}

/// [`reclaim`] for a track found by [`survey_ignoring`], passed that
/// survey's [`Survey::vouched`]. The rescan before the delete excuses
/// those very processes, matched by pid and token: if one has exited
/// or its pid now names another process, the vouch is void and the track
/// is kept; a new opaque process keeps it too. A process can still enter
/// the track after this last scan — the same window [`reclaim`] has.
pub fn reclaim_ignoring(
    project: &Path,
    track: &StaleTrack,
    patch: &Path,
    vouched: &[OpaqueProcess],
) -> Result<PathBuf> {
    let patch = save_patch(track, patch)?;
    // `stale_tracks` may have run a while ago; look again right before the
    // delete so a process that has since entered the track keeps it. The
    // saved patch is dropped: nothing was reclaimed.
    let scan = super::occupied::scan_excusing(vouched);
    if super::occupied::shields(&track.path, &scan) {
        let _ = std::fs::remove_file(&patch);
        let _ = std::fs::remove_file(deleted_list(&patch));
        if let Some(pid) = scan.vouch_lost {
            bail!(
                "{} kept: pid {pid} has exited or now belongs to another process \
                 since the survey, so the --ignore-opaque vouch no longer holds; \
                 run prune again",
                track.path.display()
            );
        }
        bail!(
            "{} is in use by a live process (or the process list could not be read); kept",
            track.path.display()
        );
    }
    let removed = run_git(
        project,
        &["worktree", "remove", "--force", "--force"],
        Some(&track.path),
    );
    if removed.is_err() {
        if track.path.exists() {
            std::fs::remove_dir_all(&track.path)
                .with_context(|| format!("remove {}", track.path.display()))?;
        }
        run_git(project, &["worktree", "prune"], None).context("git worktree prune")?;
    }
    Ok(patch)
}

/// Upper bound on `-N` suffixes tried before giving up on a destination.
const MAX_PATCH_SUFFIX: u32 = 10_000;

/// Create a fresh, empty file at `want` or the first free `<stem>-N.patch`
/// beside it whose deleted-list is free too. `create_new` makes the
/// reservation atomic, so two sweeps racing for one name never share it.
fn reserve_patch(want: &Path) -> Result<(PathBuf, std::fs::File)> {
    if let Some(parent) = want.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let stem = want
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = want.extension().map(|e| e.to_string_lossy().into_owned());
    for n in 1..=MAX_PATCH_SUFFIX {
        let candidate = if n == 1 {
            want.to_path_buf()
        } else {
            let name = match &ext {
                Some(e) => format!("{stem}-{n}.{e}"),
                None => format!("{stem}-{n}"),
            };
            want.with_file_name(name)
        };
        if deleted_list(&candidate).exists() {
            continue;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => return Ok((candidate, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create {}", candidate.display())),
        }
    }
    bail!("no free patch name beside {}", want.display())
}

fn save_patch(track: &StaleTrack, patch: &Path) -> Result<PathBuf> {
    let index = track.git_dir.join(PATCH_INDEX);
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("--git-dir")
            .arg(&track.git_dir)
            .arg("--work-tree")
            .arg(&track.path)
            .args(args)
            .current_dir(&track.path)
            .env("GIT_INDEX_FILE", &index)
            .output()
    };
    let src = track.git_dir.join("index");
    let has_index = src.is_file();
    if has_index {
        std::fs::copy(&src, &index).context("copy track index")?;
    }
    // A half-created track never finished its checkout — with no index, or
    // with one copied before a clone that died midway (ENOSPC). Its missing
    // paths were never cloned, not deleted, so it gets no deleted-list.
    let checked_out = has_index && track.reason != StaleReason::Incomplete;
    let result = (|| -> Result<(Vec<u8>, Vec<u8>)> {
        let added = git(&["add", "-A", "--", "."]).context("spawn git add")?;
        if !added.status.success() {
            bail!(
                "git add failed: {}",
                String::from_utf8_lossy(&added.stderr).trim()
            );
        }
        let diff = |args: &[&str]| -> Result<Vec<u8>> {
            let out = git(args).context("spawn git diff")?;
            if !out.status.success() {
                bail!(
                    "git diff failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(out.stdout)
        };
        let changes = diff(&["diff", "--cached", "--binary", "--diff-filter=d", "HEAD"])?;
        let deleted = if checked_out {
            diff(&["diff", "--cached", "--name-only", "--diff-filter=D", "HEAD"])?
        } else {
            Vec::new()
        };
        Ok((changes, deleted))
    })();
    let _ = std::fs::remove_file(&index);
    let (changes, deleted) = result?;
    let (patch, mut file) = reserve_patch(patch)?;
    // Set only once *this* call created the deleted-list, so the cleanup
    // below never removes a list some other salvage owns.
    let mut created_list: Option<PathBuf> = None;
    let mut written = || -> Result<()> {
        use std::io::Write as _;
        file.write_all(&changes)
            .and_then(|()| file.sync_all())
            .with_context(|| format!("write {}", patch.display()))?;
        if !deleted.is_empty() {
            let list = deleted_list(&patch);
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&list)
                .with_context(|| format!("create {}", list.display()))?;
            created_list = Some(list.clone());
            f.write_all(&deleted)
                .and_then(|()| f.sync_all())
                .with_context(|| format!("write {}", list.display()))?;
        }
        Ok(())
    };
    if let Err(e) = written() {
        // Nothing was removed yet; drop the half-written reservation. A
        // leftover deleted-list would make `reserve_patch` skip this name
        // forever, so it goes too.
        let _ = std::fs::remove_file(&patch);
        if let Some(list) = created_list {
            let _ = std::fs::remove_file(list);
        }
        return Err(e);
    }
    Ok(patch)
}

/// The project whose `.worktrees/` holds the turn tracks `dir` belongs to.
///
/// Inside a turn track (its private git dir carries the turn base file) that
/// is the checkout owning the track, `<project>/.worktrees/<name>` → its
/// `<project>`. Anywhere else it is `dir`'s own checkout root — including an
/// ordinary linked worktree, which [`super::TurnTrack::create`] accepts as a
/// project and gives its own `.worktrees/`. Errors for a bare repository,
/// which has no checkout to hold tracks.
pub fn project_root(dir: &Path) -> Result<PathBuf> {
    let bare = Command::new("git")
        .args(["rev-parse", "--is-bare-repository"])
        .current_dir(dir)
        .output()
        .context("spawn git rev-parse --is-bare-repository")?;
    if bare.status.success() && String::from_utf8_lossy(&bare.stdout).trim() == "true" {
        bail!(
            "{} is a bare repository: no checkout holds turn tracks",
            dir.display()
        );
    }
    let (top, _) = super::git_toplevel(dir)?;
    let is_track = super::absolute_git_dir(&top)
        .map(|g| g.join(BASE_FILE).is_file())
        .unwrap_or(false);
    if !is_track {
        return Ok(top);
    }
    let owner = top
        .parent()
        .filter(|w| w.file_name().is_some_and(|n| n == WORKTREES_DIR))
        .and_then(Path::parent)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "turn track {} is not under a project's {WORKTREES_DIR}/",
                top.display()
            )
        })?;
    super::canonicalize(owner).with_context(|| format!("canonicalize {}", owner.display()))
}

/// Where [`reclaim`] lists the paths the track deleted, beside `patch`.
pub fn deleted_list(patch: &Path) -> PathBuf {
    patch.with_extension("deleted.txt")
}
