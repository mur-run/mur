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
//! `interp_ok` accepts both its written path and the path of the object
//! actually opened (the policy refuses the read-protected credential paths,
//! so neither a doctored header nor a swap after the check can turn into a
//! read grant on a key), and — when the opened file has more than one name —
//! it is not, by device and inode, any file under the protected roots. A
//! Landlock rule binds the inode, so a hard link to a key outside the
//! protected paths would otherwise pass every path check. `Execute` alone is
//! no way out: the kernel opens an ELF interpreter `O_RDONLY | __FMODE_EXEC`
//! (`fs/exec.c` `do_open_execat`), and Landlock asks `ReadFile` for that open
//! (`security/landlock/fs.c` `get_required_file_open_access`).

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
/// directory all reach the same inode. Its interpreter is then never looked
/// at. An interpreter is dropped on the same tests, and `interp_ok` must
/// accept both the path as written and the path of the object actually
/// opened ([`opened_path`]); when the opened path cannot be read the
/// interpreter is refused. Judging the opened object is what closes the
/// window between checking a path and binding whatever it then names. An
/// interpreter whose link count is above one must also not share an identity
/// with any file under `protected` ([`ProtectedIds`]); when that cannot be
/// established it is refused.
///
/// Rules are deduplicated by file identity, but every literal has its own
/// `PT_INTERP` read even when the same file was already admitted as another
/// literal's interpreter, so the result does not depend on allowlist order.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn open_exec_files(
    literals: &[PathBuf],
    deny: &[PathBuf],
    interp_ok: impl Fn(&Path) -> bool,
    protected: &[PathBuf],
) -> Vec<ExecFile> {
    let mut protected = ProtectedIds::new(protected);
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
        if denied(literal, &id) {
            continue;
        }
        let interps = if expanded.contains(&id) {
            Vec::new()
        } else {
            expanded.push(id.clone());
            interpreter_paths(&mut file)
        };
        admit(literal, file, id, &mut out);
        for interp in interps {
            let Some(f) = open_interpreter(&interp, &interp_ok) else {
                continue;
            };
            let Some(iid) = FileId::of_file(&f, &interp) else {
                continue;
            };
            if protected.holds(&f, &iid) {
                tracing::warn!(path = %interp.display(), "ELF interpreter is, or may be, a protected file under another name; not granted");
                continue;
            }
            if !denied(&interp, &iid) {
                admit(&interp, f, iid, &mut out);
            }
        }
    }
    out
}

/// `interp` opened as a regular file, kept only if `interp_ok` accepts the
/// path as written and the path of the opened object.
fn open_interpreter(interp: &Path, interp_ok: &impl Fn(&Path) -> bool) -> Option<File> {
    let refused = |p: &Path| {
        tracing::warn!(path = %p.display(), "ELF interpreter is in a protected path; not granted");
        None
    };
    if !interp_ok(interp) {
        return refused(interp);
    }
    let f = open_regular(interp)?;
    let Some(real) = opened_path(&f) else {
        tracing::warn!(path = %interp.display(), "ELF interpreter's opened path is unknown; not granted");
        return None;
    };
    if !interp_ok(&real) {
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
/// the kernel install re-checks each one), and each interpreter — as written
/// and canonical — in literal order, only when read from a literal that opens as a regular
/// file and accepted by `interp_ok`.
pub(crate) fn report_exec_files(
    literals: &[PathBuf],
    interp_ok: impl Fn(&Path) -> bool,
    protected: &[PathBuf],
) -> Vec<PathBuf> {
    let mut protected = ProtectedIds::new(protected);
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    for literal in literals {
        push(literal.clone());
        let Some(mut f) = open_regular(literal) else {
            continue;
        };
        for i in interpreter_paths(&mut f).into_iter().filter(|i| {
            interp_ok(i)
                && open_regular(i).is_some_and(|f| {
                    FileId::of_file(&f, i).is_some_and(|id| !protected.holds(&f, &id))
                })
        }) {
            let canon = std::fs::canonicalize(&i).ok();
            push(i);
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

/// The identities of every file under the protected roots, collected on
/// first need. Only an interpreter with more than one name needs it: a file
/// with a single link has no name but the opened path `interp_ok` already
/// judged. A root that is missing holds nothing; one that cannot be read in
/// full makes the set unknown, and an unknown set refuses every multiply
/// linked interpreter. Symlinks inside a root are not followed — the rule
/// would bind their target, which is judged on its own path.
struct ProtectedIds<'a> {
    roots: &'a [PathBuf],
    ids: Option<Option<Vec<FileId>>>,
}

impl<'a> ProtectedIds<'a> {
    fn new(roots: &'a [PathBuf]) -> Self {
        Self { roots, ids: None }
    }

    /// Whether the opened `f` is, or cannot be shown not to be, protected.
    fn holds(&mut self, f: &File, id: &FileId) -> bool {
        if !has_other_names(f) {
            return false;
        }
        let roots = self.roots;
        match self.ids.get_or_insert_with(|| collect_ids(roots)) {
            Some(ids) => ids.contains(id),
            None => true,
        }
    }
}

#[cfg(unix)]
fn has_other_names(f: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    f.metadata().map_or(true, |m| m.nlink() > 1)
}

/// Off Unix a `FileId` is the canonical path, which `interp_ok` judged.
#[cfg(not(unix))]
fn has_other_names(_f: &File) -> bool {
    false
}

fn collect_ids(roots: &[PathBuf]) -> Option<Vec<FileId>> {
    let mut ids = Vec::new();
    let mut stack: Vec<PathBuf> = Vec::new();
    for root in roots {
        match std::fs::symlink_metadata(root) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
            Ok(_) => stack.push(root.clone()),
        }
    }
    while let Some(p) = stack.pop() {
        let m = std::fs::symlink_metadata(&p).ok()?;
        if m.is_dir() {
            for e in std::fs::read_dir(&p).ok()? {
                stack.push(e.ok()?.path());
            }
        } else if m.is_file() {
            ids.push(FileId::of_path(&p)?);
        }
    }
    Some(ids)
}

#[cfg(test)]
#[path = "exec_files_tests.rs"]
mod tests;
