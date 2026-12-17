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
//! is a regular file, is not a denied `mur` CLI file, and passes the
//! caller's `interp_ok` (the policy refuses the read-protected credential
//! paths, so a doctored header cannot turn into a read grant on a key).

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
/// at. An interpreter is dropped on the same tests plus `interp_ok`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn open_exec_files(
    literals: &[PathBuf],
    deny: &[PathBuf],
    interp_ok: impl Fn(&Path) -> bool,
) -> Vec<ExecFile> {
    let deny_ids: Vec<FileId> = deny.iter().filter_map(|d| FileId::of_path(d)).collect();
    let mut out: Vec<ExecFile> = Vec::new();
    let mut seen: Vec<FileId> = Vec::new();
    let mut admit = |path: &Path, file: File, out: &mut Vec<ExecFile>| -> Option<usize> {
        let id = FileId::of_file(&file, path)?;
        if deny_ids.contains(&id) {
            tracing::warn!(path = %path.display(), "exec file is a denied mur CLI file; not granted");
            return None;
        }
        if seen.contains(&id) {
            return None;
        }
        seen.push(id);
        out.push(ExecFile {
            path: path.to_path_buf(),
            file,
        });
        Some(out.len() - 1)
    };
    for literal in literals {
        let Some(file) = open_regular(literal) else {
            tracing::warn!(path = %literal.display(), "exec literal is not a regular file; not granted");
            continue;
        };
        let Some(i) = admit(literal, file, &mut out) else {
            continue;
        };
        for interp in interpreter_paths(&mut out[i].file) {
            if !interp_ok(&interp) {
                tracing::warn!(path = %interp.display(), "ELF interpreter is in a protected path; not granted");
                continue;
            }
            if let Some(f) = open_regular(&interp) {
                admit(&interp, f, &mut out);
            }
        }
    }
    out
}

/// The paths [`open_exec_files`] would grant, as `exec_reach` reports them:
/// every literal as configured (the report predicts the configured reach;
/// the kernel install re-checks each one), and each interpreter — as written
/// and canonical — in literal order, only when read from a literal that opens as a regular
/// file and accepted by `interp_ok`.
pub(crate) fn report_exec_files(
    literals: &[PathBuf],
    interp_ok: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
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
        for i in interpreter_paths(&mut f)
            .into_iter()
            .filter(|i| interp_ok(i))
        {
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
#[derive(PartialEq, Eq)]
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
