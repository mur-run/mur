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
//! a symlink into it, is no read grant either. `Execute` alone is no way out: the kernel opens an
//! ELF interpreter `O_RDONLY | __FMODE_EXEC` (`fs/exec.c` `do_open_execat`),
//! and Landlock asks `ReadFile` for that open (`security/landlock/fs.c`
//! `get_required_file_open_access`).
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
//! A literal with more than one name (`st_nlink > 1`) never names an
//! interpreter: the write check is by path, and a second name under
//! `fs_write` would let the agent rewrite the file the allowlisted name
//! still passes as (#2931 review). The literal itself is still granted;
//! only its `PT_INTERP` is not read.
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
    interp_trusted: impl Fn(&Path) -> bool,
    grantable: impl Fn(&Path) -> bool,
) -> Vec<ExecFile> {
    let deny_ids: Vec<FileId> = deny.iter().filter_map(|d| FileId::of_path(d)).collect();
    let mut out: Vec<ExecFile> = Vec::new();
    let mut granted: Vec<FileId> = Vec::new();
    let mut expanded: Vec<FileId> = Vec::new();
    let mut admit = |path: &Path, file: File, id: FileId, out: &mut Vec<ExecFile>| {
        if !granted.contains(&id) {
            granted.push(id);
            out.push(ExecFile {
                path: path.to_path_buf(),
                file,
            });
        }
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
            tracing::warn!(path = %literal.display(), "exec literal is not a regular file; not granted");
            continue;
        };
        let Some(id) = FileId::of_file(&file, literal) else {
            continue;
        };
        if denied(literal, &id) || literal_refused(literal, &file, &grantable) {
            continue;
        }
        // A file counts as expanded only once a trusted name expanded it: an
        // untrusted alias (a symlink in a writable directory) must not use up
        // the expansion its trusted real path is owed (#2931 re-review).
        let interps = if expanded.contains(&id) {
            Vec::new()
        } else if let Some(found) =
            literal_interpreters(literal, &mut file, &interp_trusted, &grantable)
        {
            expanded.push(id.clone());
            found
        } else {
            Vec::new()
        };
        admit(literal, file, id, &mut out);
        for (interp, f, iid) in interps {
            if !denied(&interp, &iid) {
                admit(&interp, f, iid, &mut out);
            }
        }
    }
    out
}

/// The interpreters `literal`'s open file grants: `None` when
/// [`literal_trusted`] refuses it, else its `PT_INTERP` (possibly empty),
/// each opened and kept only if [`open_interpreter`] accepts it. `None` and
/// `Some(vec![])` differ: only a trusted literal marks its file expanded.
/// Shared by the install and the report, so both decide on one open file by
/// the same code.
fn literal_interpreters(
    literal: &Path,
    file: &mut File,
    interp_trusted: &impl Fn(&Path) -> bool,
    grantable: &impl Fn(&Path) -> bool,
) -> Option<Vec<(PathBuf, File, FileId)>> {
    if !literal_trusted(literal, file, interp_trusted) {
        return None;
    }
    let mut out = Vec::new();
    for interp in interpreter_paths(file) {
        let Some(f) = open_interpreter(&interp, grantable) else {
            continue;
        };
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

/// Whether `literal`'s `PT_INTERP` may name an interpreter: `interp_trusted`
/// accepts both the path as written and the path of the object opened, so
/// neither a symlink in a writable directory nor a swap after the check
/// passes; and the open file has exactly one name, because a hard link is
/// invisible to a path test (#2931 review). An unknown opened path or link
/// count refuses.
fn literal_trusted(literal: &Path, f: &File, interp_trusted: &impl Fn(&Path) -> bool) -> bool {
    let warn = |why: &str| {
        tracing::warn!(path = %literal.display(), why, "exec literal's ELF interpreter is not granted");
        false
    };
    let Some(real) = opened_path(f) else {
        return warn("opened path is unknown");
    };
    if !interp_trusted(literal) || !interp_trusted(&real) {
        return warn("literal is writable by the agent");
    }
    match link_count(f) {
        Some(1) => {}
        Some(0) => return warn("literal has no name left (unlinked after open)"),
        Some(_) => return warn("literal has more than one name (hard link)"),
        None => return warn("literal's link count is unknown"),
    }
    true
}

/// The open file's hard-link count, `None` where it cannot be read.
#[cfg(unix)]
fn link_count(f: &File) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    f.metadata().ok().map(|m| m.nlink())
}

#[cfg(not(unix))]
fn link_count(_f: &File) -> Option<u64> {
    None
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

/// The paths [`open_exec_files`] would grant, as `exec_reach` reports them:
/// every literal as configured (the report predicts the configured reach;
/// the kernel install re-checks each one) except one `grantable` refuses,
/// and each interpreter — as written and canonical — in literal order.
///
/// Interpreters are decided by the same code as the install
/// ([`literal_interpreters`]), on one open of each literal as it stands when
/// the report runs. Three things still differ, and the install is the one enforced:
/// - `deny` is empty here — this is the reach *before* the `mur` CLI denies,
///   because `SandboxPolicy::landlock_exec_denies` is computed from it; a
///   denied file is reported, and the install drops it.
/// - The report opens the files itself. A file changed between the report
///   and the seal is judged again by the install, not by this list.
/// - Each interpreter is listed as written and as canonicalized; the install
///   binds one open file for both names.
pub(crate) fn report_exec_files(
    literals: &[PathBuf],
    interp_trusted: impl Fn(&Path) -> bool,
    grantable: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for literal in literals {
        // The written path is judged whether or not the literal opens; an
        // opened one is then judged on that same descriptor throughout.
        if !grantable(literal) {
            continue;
        }
        let Some(mut file) = open_regular(literal) else {
            push(literal.clone());
            continue;
        };
        if literal_refused(literal, &file, &grantable) {
            continue;
        }
        push(literal.clone());
        let interps = literal_interpreters(literal, &mut file, &interp_trusted, &grantable);
        for (interp, _, _) in interps.unwrap_or_default() {
            let canon = std::fs::canonicalize(&interp).ok();
            push(interp);
            if let Some(c) = canon {
                push(c);
            }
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
