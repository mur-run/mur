//! The file exec rules: each allowlisted literal, opened once, plus the ELF
//! interpreter read out of that same open file (#2911, #2912).
//!
//! Everything about a literal is decided on the descriptor the Landlock rule
//! will bind — its type, its identity against the `mur` CLI denies, and its
//! `PT_INTERP` — so no answer describes a different object than the one
//! granted. An interpreter exists only as a consequence of its literal: a
//! literal that is skipped grants no interpreter.
//!
//! Trust boundary: an allowlisted literal is trusted as it stands when the
//! agent seals. Whoever can rewrite it can already choose what it runs, so
//! its `PT_INTERP` adds no reach there — except that the interpreter rule
//! also carries `ReadFile`, which is why an interpreter is granted only if it
//! is a regular file, is not a denied `mur` CLI file, the caller's
//! `grantable` accepts both its written path and the path of the object
//! actually opened (the policy refuses the read-protected credential paths,
//! so neither a doctored header nor a swap after the check can turn into a
//! read grant on a key). The literal's own rule carries `ReadFile` too, so
//! it passes the same `grantable` test: an allowlist entry under `keys/`, or
//! a symlink into it, is no read grant either. And where the agent could
//! redirect the literal's name, or the interpreter path its `PT_INTERP`
//! names — it or a name on its path sits under a write grant — the file it
//! opens must already be readable through a directory grant, so a swapped
//! symlink cannot become a read grant (#2931 review). `Execute` alone is no
//! way out: the kernel opens an ELF interpreter `O_RDONLY | __FMODE_EXEC`
//! (`fs/exec.c` `do_open_execat`), and Landlock asks `ReadFile` for that
//! open (`security/landlock/fs.c` `get_required_file_open_access`).
//!
//! The guarantee is by path, like every other read rule in the sandbox. A
//! key with a second name outside the protected paths would pass — and would
//! pass a plain `fs_read` grant on that directory just the same. No inode
//! scan of the protected roots is done (#2915 round 4): a sandboxed agent
//! cannot make such a name, because the roots are neither readable nor
//! writable to it and Landlock (ABI ≥ 2, `Refer`) refuses a `link` or
//! `rename` that would give a file more access at its new name —
//! `linux::credential_link_probe` proves it on a real kernel. A scan would
//! also race any change to the roots and grow with them.
//!
//! A literal with more than one name (`st_nlink > 1`) names no interpreter
//! when the sandboxed uid can write the file's contents: the write check is
//! by path, and a second name under `fs_write` would let the agent rewrite
//! the file the allowlisted name still passes as (#2931 review). That
//! threat needs write permission on the inode, so a multi-name file the uid
//! cannot write — root-owned and not group/other-writable, as the Nix
//! store, busybox, git's libexec and versioned perl/python are — is trusted
//! like a single-name one (`link_trust`). A file the uid owns counts as
//! writable at any mode (it may `chmod` it), and so does one with an
//! extended ACL or under a write-overriding capability (#2931 qa review).
//! Unknown owner, mode, ACL or identity refuses, and so does a file with no
//! name left. The literal itself is
//! granted either way; only its `PT_INTERP` is not read.
//!
//! Out of scope, by decision: a second name that already exists when the
//! agent seals, or that a process outside the sandbox makes. Such a hard
//! link is not refused here, by `fs_read`, or by anything else in the
//! sandbox. Credential isolation assumes the protected roots hold the only
//! names of their files; whoever runs outside the sandbox under the same
//! uid can read the key directly and is not what this boundary contains.

use std::fs::File;
use std::path::{Path, PathBuf};

use super::elf_interp::elf_interpreter_of;
use super::link_trust::{Identity, LinkVerdict, file_stat, link_verdict};

/// One file rule: the path it was opened through (for logs and reports) and
/// the open file the rule binds.
// Only Linux installs file rules; elsewhere only the report half runs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct ExecFile {
    pub path: PathBuf,
    pub file: File,
}

/// Open each literal and its interpreter as a file rule source.
///
/// A literal is dropped when it does not open as a regular file (missing, a
/// directory, a symlink to one, a FIFO) or when the opened file is one of
/// `deny` under any name — symlink, hard link, or a path through a symlinked
/// directory all reach the same inode — or when `grantable` refuses it
/// ([`literal_refused`]). Its interpreter is then never looked at. An
/// interpreter is dropped on the same tests, and `grantable` must
/// accept both the path as written and the path of the object actually
/// opened ([`opened_path`]); when the opened path cannot be read the
/// interpreter is refused. Judging the opened object is what closes the
/// window between checking a path and binding whatever it then names.
///
/// Rules are deduplicated by file identity, but every literal has its own
/// `PT_INTERP` read even when the same file was already admitted as another
/// literal's interpreter, so the result does not depend on allowlist order.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn open_exec_files(
    literals: &[PathBuf],
    deny: &[PathBuf],
    judge: &ExecJudge<'_>,
) -> Vec<ExecFile> {
    walk_exec_files(literals, deny, judge)
        .into_iter()
        .filter_map(|w| match (w.file, w.first) {
            (Some(file), true) => Some(ExecFile { path: w.path, file }),
            _ => None,
        })
        .collect()
}

/// The three questions the policy answers about a path, bundled so the
/// install and the report cannot be handed different ones.
pub(crate) struct ExecJudge<'a> {
    /// The agent can neither rewrite this name nor any symlink on its way
    /// to the file ([`super::SandboxPolicy::name_unredirectable`]).
    pub unredirectable: &'a dyn Fn(&Path) -> bool,
    /// Already readable to the agent through a read, write or exec
    /// directory grant, so a rule on it adds no read reach.
    pub readable: &'a dyn Fn(&Path) -> bool,
    /// Already readable *and executable* through a directory grant carrying
    /// both; in Strict only the exec directories (#2965).
    pub executable: &'a dyn Fn(&Path) -> bool,
    /// Not inside a read-protected credential path.
    pub grantable: &'a dyn Fn(&Path) -> bool,
}

/// One step of [`walk_exec_files`]: a path the report lists, the open file
/// when there is one, and whether this is the first admission of that file
/// (the install binds each file once).
struct WalkStep {
    path: PathBuf,
    file: Option<File>,
    first: bool,
    interp: bool,
}

/// The one judgement both [`open_exec_files`] and [`report_exec_files`]
/// read (#2924): every literal opened once, judged on that descriptor —
/// regular file, not a denied `mur` CLI file by identity, not refused by
/// `grantable` on its written or opened path, and, when its name is one the
/// agent could redirect, bound only to a file it can already read (#2921) —
/// then its interpreters, under the same deny. A grantable literal that does
/// not open is emitted without a file: the report lists it as configured,
/// the install skips it.
fn walk_exec_files(literals: &[PathBuf], deny: &[PathBuf], judge: &ExecJudge<'_>) -> Vec<WalkStep> {
    let deny_ids: Vec<FileId> = deny.iter().filter_map(|d| FileId::of_path(d)).collect();
    let mut out: Vec<WalkStep> = Vec::new();
    let mut granted: Vec<FileId> = Vec::new();
    let mut expanded: Vec<FileId> = Vec::new();
    let mut emit = |path: &Path, file: File, id: FileId, interp: bool, out: &mut Vec<WalkStep>| {
        let first = !granted.contains(&id);
        if first {
            granted.push(id);
        }
        out.push(WalkStep {
            path: path.to_path_buf(),
            file: Some(file),
            first,
            interp,
        });
    };
    let denied = |path: &Path, id: &FileId| {
        let hit = deny_ids.contains(id);
        if hit {
            tracing::warn!(path = %path.display(), "exec file is a denied mur CLI file; not granted");
        }
        hit
    };
    for literal in literals {
        let Some(mut file) = open_regular(literal) else {
            if (judge.grantable)(literal) {
                tracing::warn!(path = %literal.display(), "exec literal is not a regular file; not granted");
                out.push(WalkStep {
                    path: literal.clone(),
                    file: None,
                    first: false,
                    interp: false,
                });
            }
            continue;
        };
        let Some(id) = FileId::of_file(&file, literal) else {
            continue;
        };
        if denied(literal, &id)
            || literal_refused(literal, &file, &judge.grantable)
            || redirected(literal, &file, judge)
        {
            continue;
        }
        // A file counts as expanded only once a trusted name expanded it: an
        // untrusted alias (a symlink in a writable directory) must not use up
        // the expansion its trusted real path is owed (#2931 re-review).
        let interps = if expanded.contains(&id) {
            Vec::new()
        } else if let Some(found) = literal_interpreters(literal, &mut file, judge) {
            expanded.push(id.clone());
            found
        } else {
            Vec::new()
        };
        emit(literal, file, id, false, &mut out);
        for (interp, f, iid) in interps {
            if !denied(&interp, &iid) {
                emit(&interp, f, iid, true, &mut out);
            }
        }
    }
    out
}

/// Whether `name` — a literal, or an interpreter its `PT_INTERP` names — is
/// one the agent could point elsewhere (it, or a name on its way to the
/// file, sits under a write grant) and the file it now opens is not one the
/// agent can already read (#2931 review, Critical; re-review for
/// `PT_INTERP`). Both rules carry `ReadFile`, so such a name would turn a
/// swapped symlink into a read grant on any file the uid can open. An
/// unknown opened path refuses.
///
/// A name that opens exactly the file it spells (no symlink on the way) is
/// judged by `readable`: the user named that file, so `Execute` on it is
/// what they asked for. A name that opens a different file is judged by
/// `executable`, the grants carrying both `ReadFile` and `Execute` — in
/// Strict the exec directories alone — so a redirected name cannot make an
/// already-readable file executable (#2965). An alias spelling (e.g. macOS
/// `/var` vs `/private/var`) counts as different and fails closed.
///
/// A name counts as trusted only if the object actually opened is trusted
/// too, as in [`literal_trusted`]: `unredirectable` walks path text, so a
/// link swapped between that walk and the open would otherwise bind a file
/// the walk never saw (#2931 council review). No link-count test here: a
/// hard link changes who can rewrite the file, not which file the name
/// opens, and refusing it would drop multi-name system binaries in Strict.
fn redirected(name: &Path, f: &File, judge: &ExecJudge<'_>) -> bool {
    let real = literal_real_path(name, f);
    let trusted =
        (judge.unredirectable)(name) && real.as_deref().is_some_and(|r| (judge.unredirectable)(r));
    if trusted {
        return false;
    }
    let readable = real.is_some_and(|r| {
        if r == name {
            (judge.readable)(&r)
        } else {
            (judge.executable)(&r)
        }
    });
    if !readable {
        tracing::warn!(
            path = %name.display(),
            "exec file's name is writable by the agent and its file is not otherwise readable; not granted"
        );
    }
    !readable
}

/// The interpreters `literal`'s open file grants: `None` when
/// [`literal_trusted`] refuses it, else its `PT_INTERP` (possibly empty),
/// each opened and kept only if [`open_interpreter`] accepts it and its name
/// is not [`redirected`] to a file the agent cannot already read. `None` and
/// `Some(vec![])` differ: only a trusted literal marks its file expanded.
/// Shared by the install and the report, so both decide on one open file by
/// the same code.
fn literal_interpreters(
    literal: &Path,
    file: &mut File,
    judge: &ExecJudge<'_>,
) -> Option<Vec<(PathBuf, File, FileId)>> {
    if !literal_trusted(literal, file, &judge.unredirectable) {
        return None;
    }
    let mut out = Vec::new();
    for interp in interpreter_paths(file) {
        let Some(f) = open_interpreter(&interp, &judge.grantable) else {
            continue;
        };
        if redirected(&interp, &f, judge) {
            continue;
        }
        if let Some(iid) = FileId::of_file(&f, &interp) {
            out.push((interp, f, iid));
        }
    }
    Some(out)
}

/// Whether `grantable` refuses `literal` itself: its written path, or the
/// object opened — so a symlink into a protected path, or a swap after the
/// check, is judged on what the rule would bind. The literal rule carries
/// `ReadFile`, so this is the same protected-path test an interpreter gets.
fn literal_refused(literal: &Path, f: &File, grantable: &impl Fn(&Path) -> bool) -> bool {
    let real = literal_real_path(literal, f);
    let refused = refused_on(literal, real.as_deref(), grantable);
    if refused && real.is_none() && grantable(literal) {
        tracing::warn!(path = %literal.display(), "exec literal's opened path is unknown; not granted");
    } else if refused {
        tracing::warn!(path = %literal.display(), "exec literal is in a protected path; not granted");
    }
    refused
}

/// The refusal itself, on the path the rule would bind. An unknown path
/// (`None`) refuses: the literal cannot be shown to sit outside a protected
/// path, so it fails closed exactly as [`literal_trusted`] and
/// [`open_interpreter`] do (#2931 review item 1).
fn refused_on(literal: &Path, real: Option<&Path>, grantable: &impl Fn(&Path) -> bool) -> bool {
    !grantable(literal) || real.is_none_or(|r| !grantable(r))
}

/// The path of the object a literal's rule would bind. On Linux — the only
/// platform that installs the rule — that is the kernel's own answer and
/// nothing else: no path re-resolved after the open stands in for it.
#[cfg(target_os = "linux")]
fn literal_real_path(_literal: &Path, f: &File) -> Option<PathBuf> {
    opened_path(f)
}

/// Elsewhere only the reach report runs, never an install, so where the
/// platform cannot name the opened file the canonical path stands in.
#[cfg(not(target_os = "linux"))]
fn literal_real_path(literal: &Path, f: &File) -> Option<PathBuf> {
    opened_path(f).or_else(|| std::fs::canonicalize(literal).ok())
}

/// Whether `literal`'s `PT_INTERP` may name an interpreter: `unredirectable`
/// accepts both the path as written and the path of the object opened, so
/// neither a symlink in a writable directory nor a swap after the check
/// passes; and the open file must not be a writable hard link: a second name
/// under a write grant would rewrite the file the allowlisted name passes
/// as, and a path test cannot see it — but only if the uid can write the
/// inode (or own it, or an ACL or capability may let it), so a multi-name
/// file it cannot write is trusted ([`link_verdict`], #2931 review). An
/// unknown opened path, owner, mode, identity or link count refuses.
fn literal_trusted(literal: &Path, f: &File, unredirectable: &impl Fn(&Path) -> bool) -> bool {
    let warn = |why: &str| {
        tracing::warn!(path = %literal.display(), why, "exec literal's ELF interpreter is not granted");
        false
    };
    let Some(real) = opened_path(f) else {
        return warn("opened path is unknown");
    };
    if !unredirectable(literal) || !unredirectable(&real) {
        return warn("literal is writable by the agent");
    }
    let Some(stat) = file_stat(f) else {
        return warn("literal's link count, owner or mode is unknown");
    };
    verdict_admits(literal, link_verdict(&stat, Identity::current))
}

/// Whether a literal judged `verdict` may name an interpreter: only
/// [`LinkVerdict::Trusted`] does; every other verdict, `Unknown` included,
/// refuses with a warning.
fn verdict_admits(literal: &Path, verdict: LinkVerdict) -> bool {
    let warn = |why: &str| {
        tracing::warn!(path = %literal.display(), why, "exec literal's ELF interpreter is not granted");
        false
    };
    match verdict {
        LinkVerdict::Trusted => true,
        LinkVerdict::Unlinked => warn("literal has no name left (unlinked after open)"),
        LinkVerdict::WritableHardLink => warn(
            "literal has more than one name and the agent's uid owns or can write it (hard link)",
        ),
        LinkVerdict::Unknown => warn("the agent's identity or the literal's ACL is unknown"),
    }
}

/// `interp` opened as a regular file, kept only if `grantable` accepts the
/// path as written and the path of the opened object.
fn open_interpreter(interp: &Path, grantable: &impl Fn(&Path) -> bool) -> Option<File> {
    let refused = |p: &Path| {
        tracing::warn!(path = %p.display(), "ELF interpreter is in a protected path; not granted");
        None
    };
    if !grantable(interp) {
        return refused(interp);
    }
    let f = open_regular(interp)?;
    let Some(real) = opened_path(&f) else {
        tracing::warn!(path = %interp.display(), "ELF interpreter's opened path is unknown; not granted");
        return None;
    };
    if !grantable(&real) {
        return refused(&real);
    }
    Some(f)
}

/// The path the kernel holds for an open file — the object a rule on `f`
/// would bind, whatever its path named when it was checked. `None` where the
/// platform cannot say, which refuses the interpreter.
#[cfg(target_os = "linux")]
fn opened_path(f: &File) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())).ok()
}

#[cfg(target_os = "macos")]
fn opened_path(f: &File) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `F_GETPATH` writes at most `PATH_MAX` bytes into `buf`.
    let rc = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
    if rc == -1 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len])))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn opened_path(_f: &File) -> Option<PathBuf> {
    None
}

/// The paths [`open_exec_files`] would grant, as `exec_reach` reports them,
/// in literal order: read off the same [`walk_exec_files`] judgement under
/// the same `deny`, so the two cannot drift (#2924). Two documented
/// differences remain, and the install is the one enforced:
/// - A grantable literal that does not open is listed as configured (the
///   report predicts the configured reach); the install skips it.
/// - Each interpreter is listed as written and as canonicalized; the install
///   binds one open file for both names.
///
/// The report opens the files itself, so a file changed between the report
/// and the seal is judged again by the install, not by this list.
pub(crate) fn report_exec_files(
    literals: &[PathBuf],
    deny: &[PathBuf],
    judge: &ExecJudge<'_>,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for w in walk_exec_files(literals, deny, judge) {
        let canon = if w.interp {
            std::fs::canonicalize(&w.path).ok()
        } else {
            None
        };
        push(w.path);
        if let Some(c) = canon {
            push(c);
        }
    }
    out
}

/// `path` opened, kept only if the opened object is a regular file. Unix
/// opens with `O_NONBLOCK` so a FIFO swapped in cannot hang the seal; the
/// type is then read with `fstat` on the descriptor itself.
fn open_regular(path: &Path) -> Option<File> {
    let f = open_read(path).or_else(|| open_path_only(path))?;
    f.metadata().ok()?.is_file().then_some(f)
}

fn open_read(path: &Path) -> Option<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    opts.open(path).ok()
}

/// An execute-only literal (mode `0111`) cannot be opened for reading, yet
/// Landlock still needs a descriptor to bind. `O_PATH` needs no read
/// permission; its interpreter is unreadable, so none is granted.
#[cfg(target_os = "linux")]
fn open_path_only(path: &Path) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)
        .ok()
}

#[cfg(not(target_os = "linux"))]
fn open_path_only(_path: &Path) -> Option<File> {
    None
}

/// The interpreter named in the open file, as written. A missing interpreter
/// fails closed — the binary will not start — it never widens.
fn interpreter_paths(f: &mut File) -> Vec<PathBuf> {
    elf_interpreter_of(f).into_iter().collect()
}

/// What makes two names the same file: device and inode on Unix, the
/// canonical path elsewhere.
#[derive(Clone, PartialEq, Eq)]
struct FileId(#[cfg(unix)] (u64, u64), #[cfg(not(unix))] PathBuf);

impl FileId {
    #[cfg(unix)]
    fn of_file(f: &File, _path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let m = f.metadata().ok()?;
        Some(Self((m.dev(), m.ino())))
    }
    #[cfg(not(unix))]
    fn of_file(_f: &File, path: &Path) -> Option<Self> {
        Some(Self(std::fs::canonicalize(path).ok()?))
    }
    #[cfg(unix)]
    fn of_path(p: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p).ok()?;
        Some(Self((m.dev(), m.ino())))
    }
    #[cfg(not(unix))]
    fn of_path(p: &Path) -> Option<Self> {
        Some(Self(std::fs::canonicalize(p).ok()?))
    }
}

#[cfg(test)]
#[path = "exec_files_tests.rs"]
mod tests;
