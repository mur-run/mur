//! Denies that keep one agent out of another's scratch dir.

use super::sbpl_escape;
use crate::sandbox::policy::SandboxPolicy;
use std::path::{Path, PathBuf};

/// Read and write denies on everything under `<mur_home>/tmp` except this
/// agent's own scratch dir (#3095). Reads are allowed by default and all
/// agents share one uid, so file modes do not separate them.
///
/// A grant strictly inside another agent's scratch dir is kept: that is a path
/// the user named, or a git worktree of a checkout they granted. A grant of a
/// whole sibling dir, or of anything above it, does not lift the deny; Linux
/// drops those grants too. [`pty_session_denies`] still applies inside a kept
/// grant.
///
/// The directories above a kept grant stay `stat`-able, because `realpath`
/// checks each one, but they cannot be listed. The scratch root itself is not
/// denied for the same reason.
pub(super) fn scratch_denies(policy: &SandboxPolicy) -> Vec<String> {
    let chain = &policy.launch_chain;
    let aliases = |p: PathBuf| crate::sandbox::policy::with_resolved_aliases(vec![p]);
    let quoted = |p: &Path| format!("\"{}\"", sbpl_escape(&p.to_string_lossy()));
    let own: Vec<PathBuf> = chain
        .own_scratch_dir()
        .into_iter()
        .flat_map(aliases)
        .collect();
    // Seatbelt matches resolved paths, and a derived worktree grant arrives
    // only as git recorded it.
    let grants: Vec<PathBuf> = policy
        .fs_read
        .iter()
        .chain(&policy.fs_write)
        .cloned()
        .flat_map(aliases)
        .collect();
    let mut out = Vec::new();
    for root in aliases(chain.scratch_root()) {
        let mut kept: Vec<&Path> = own.iter().map(PathBuf::as_path).collect();
        let mut above: Vec<&Path> = vec![&root];
        for grant in &grants {
            let inside_sibling = !own.iter().any(|o| grant.starts_with(o))
                && grant
                    .strip_prefix(&root)
                    .is_ok_and(|rest| rest.components().count() > 1);
            if !inside_sibling || kept.contains(&grant.as_path()) {
                continue;
            }
            kept.push(grant);
            for dir in grant.ancestors().skip(1).take_while(|d| *d != root) {
                if !above.contains(&dir) {
                    above.push(dir);
                }
            }
        }
        let except: String = kept
            .iter()
            .map(|p| format!(" (require-not (subpath {}))", quoted(p)))
            .chain(
                above
                    .iter()
                    .map(|p| format!(" (require-not (literal {}))", quoted(p))),
            )
            .collect();
        for op in ["file-read*", "file-write*"] {
            out.push(format!(
                "(deny {op} (require-all (subpath {}){except}))",
                quoted(&root)
            ));
        }
        // Skips the root (first entry): its entries are agent names, which
        // `<mur_home>/agents` already shows.
        for dir in &above[1..] {
            let dir = quoted(dir);
            out.push(format!("(deny file-read-data (literal {dir}))"));
            out.push(format!("(deny file-write* (literal {dir}))"));
        }
    }
    out
}

/// Read and write denies on every other agent's `mur pty` session dir
/// (`<mur_home>/tmp/<agent>/mur-pty`). Reads are allowed by default and all
/// agents share one uid, so mode 0600 alone does not protect the token that
/// guards a session. Same `require-not` carve-out, and the same reason for
/// it, as [`super::compress_store_denies`].
pub(super) fn pty_session_denies(chain: &crate::sandbox::launch_chain::LaunchChain) -> Vec<String> {
    let aliases = |p: PathBuf| crate::sandbox::policy::with_resolved_aliases(vec![p]);
    let own: String = chain
        .own_scratch_dir()
        .into_iter()
        .flat_map(aliases)
        .map(|o| {
            format!(
                " (require-not (subpath \"{}\"))",
                sbpl_escape(&o.to_string_lossy())
            )
        })
        .collect();
    let dir = mur_pty::SESSION_DIR;
    aliases(chain.scratch_root())
        .iter()
        .flat_map(|root| {
            let root = root.to_string_lossy();
            // The regex only pins the depth; `subpath` pins the tree. So a
            // character that could mean something to the regex (or close the
            // literal) may safely become a wildcard.
            let pattern: String = root
                .chars()
                .map(|c| match c {
                    '/' | '-' | '_' => c.to_string(),
                    c if c.is_ascii_alphanumeric() => c.to_string(),
                    c if c.is_ascii() => ".".to_string(),
                    _ => ".+".to_string(),
                })
                .collect();
            let root = sbpl_escape(&root);
            ["file-read*", "file-write*"].map(|op| {
                format!(
                    "(deny {op} (require-all (subpath \"{root}\") (regex #\"^{pattern}/[^/]+/{dir}(/|$)\"){own}))"
                )
            })
        })
        .collect()
}
