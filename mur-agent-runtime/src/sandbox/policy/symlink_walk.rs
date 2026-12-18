//! Component-by-component path resolution that records every name crossed.
//!
//! `canonicalize` reports only where a path ends; a caller deciding whether
//! the agent can redirect a path also needs every name crossed in the
//! middle — symlinks, and plain or missing directories a `..` climbs back
//! out of (#2931 review, twice). Shared by the no-delete launch check and
//! exec-literal trust.

use std::path::{Component, Path, PathBuf};

/// Where a path resolves and every name it crossed to get there.
#[derive(Debug)]
pub(crate) struct Walked {
    /// The physical path the kernel will reach.
    pub real: PathBuf,
    /// Every component visited, as its own physical path, in order:
    /// symlinks followed, plain directories (a `..` may climb back out of
    /// one the agent could swap for a link) and missing names (the agent
    /// could create one). Only path text: nothing is opened. Not a list
    /// of symlinks: a caller that only wants the links must check each
    /// entry itself, or it will refuse paths that merely pass through a
    /// directory (#2931 re-review).
    pub crossed: Vec<PathBuf>,
}

/// Symlink hops followed before resolution gives up, matching the kernel's
/// own `ELOOP` bound (Linux `MAXSYMLINKS`).
const MAX_SYMLINK_HOPS: usize = 40;

/// Resolve `p` the way the kernel will once every component exists, walking
/// it one component at a time. A symlink is followed even when its target
/// does not exist yet: `/data/alias/keep` with `alias -> /data/work/new-root`
/// (dangling) becomes `/data/work/new-root/keep`, because that is the
/// directory a later `mkdir` behind the alias creates. Treating a dangling
/// link as a missing name kept the rule on text the kernel never sees and
/// left the real tree deletable (review P1 on #2595, twice). A component that
/// is genuinely absent is appended as written.
///
/// Also returns every name visited on the way ([`Walked::crossed`]) — the
/// names an agent with write access there could repoint or create.
///
/// `None` when the entry has a `..`, a link loop exceeds
/// [`MAX_SYMLINK_HOPS`], or a component cannot be inspected (e.g. a file
/// used as a directory): the launch check refuses those instead of guessing.
pub(crate) fn walk_symlinks(p: &Path) -> Option<Walked> {
    if p.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(p)
    };
    let mut todo: std::collections::VecDeque<PathBuf> = p
        .components()
        .map(|c| PathBuf::from(c.as_os_str()))
        .collect();
    let mut out = PathBuf::new();
    let mut crossed: Vec<PathBuf> = Vec::new();
    let mut hops = 0;
    while let Some(c) = todo.pop_front() {
        let Some(comp) = c.components().next() else {
            continue;
        };
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(&c),
            Component::CurDir => {}
            // From a symlink target: `out` is already physical, so `..` is
            // its real parent.
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => {
                let next = out.join(name);
                crossed.push(next.clone());
                match std::fs::symlink_metadata(&next) {
                    Ok(m) if m.file_type().is_symlink() => {
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return None;
                        }
                        let target = std::fs::read_link(&next).ok()?;
                        if target.is_absolute() {
                            out = PathBuf::new();
                        }
                        for t in target.components().rev() {
                            todo.push_front(PathBuf::from(t.as_os_str()));
                        }
                    }
                    Ok(_) => out = next,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => out = next,
                    Err(_) => return None,
                }
            }
        }
    }
    Some(Walked { real: out, crossed })
}

/// [`walk_symlinks`]'s resolved path alone.
pub(crate) fn resolve_through_ancestor(p: &Path) -> Option<PathBuf> {
    walk_symlinks(p).map(|w| w.real)
}
