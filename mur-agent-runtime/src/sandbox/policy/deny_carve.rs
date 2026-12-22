//! `fs_deny` on a backend that cannot carve a deny out of a grant (#2160).
//!
//! Landlock is a pure allow-list: once a path is granted, nothing beneath it
//! can be closed again. A profile like `write: [~/work]` + `deny:
//! [~/work/secrets]` therefore cannot be installed as written. macOS reaches
//! the documented posture with a `deny` clause emitted after the allows
//! (last-match-wins); Linux has no such clause, so it goes the other way —
//! fail-closed, the same rule `LaunchChain::partition_grants` applies to the
//! launch chain:
//!
//! * A **user-declared** grant (and anything derived from one, such as a git
//!   worktree) that overlaps a deny in either direction is dropped whole and
//!   recorded, so `mur agent perm list-paths` shows it as `✗ dropped`.
//! * A **runtime-owned** grant (the agent's own home, `channels/`, system read
//!   paths, …) cannot be dropped without breaking the runtime. A deny under
//!   one of those is recorded as not enforced by the kernel instead of being
//!   silently ignored. The file tools still refuse it (`tools::fs_policy`);
//!   shell commands do not.
//!
//! The partition helpers are platform-neutral so they are tested everywhere;
//! only the call sites are Linux-gated.

use std::path::{Component, Path, PathBuf};

use super::symlink_walk::resolve_through_ancestor;
use super::{SELF_PROTECTED_AGENT_FILES, SandboxPolicy};

/// `true` when either path contains the other (component-wise).
fn overlaps_lexically(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// The path as written plus its symlink-resolved form, when that differs and
/// resolves.
fn forms(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![p.to_path_buf()];
    if let Ok(real) = std::fs::canonicalize(p)
        && real != p
    {
        v.push(real);
    }
    v
}

/// `true` when the two paths overlap as written OR once symlinks resolve.
///
/// `with_resolved_aliases` keeps a symlink grant beside its canonical target,
/// and Landlock follows the link when it installs the rule. Comparing names
/// alone would drop `/work` for `deny: [/work/secrets]` yet keep `/work-link`
/// (→ `/work`), granting the denied directory anyway. Resolving both sides
/// makes a grant and all of its aliases fall together.
fn overlaps(a: &Path, b: &Path) -> bool {
    let fb = forms(b);
    forms(a)
        .iter()
        .any(|x| fb.iter().any(|y| overlaps_lexically(x, y)))
}

/// Split user-declared grants into those that overlap no deny and those that
/// must be dropped whole. Grants inside the agent's own home are exempt: the
/// runtime force-grants that directory anyway, so dropping the user's copy
/// would change nothing but the report. Each dropped grant comes back with the
/// first deny it collided with, for the recorded reason.
pub(crate) fn partition_against_denies(
    grants: Vec<PathBuf>,
    denies: &[PathBuf],
    self_home: &Path,
) -> (Vec<PathBuf>, Vec<(PathBuf, PathBuf)>) {
    let mut kept = Vec::with_capacity(grants.len());
    let mut dropped = Vec::new();
    for g in grants {
        if g.starts_with(self_home) {
            kept.push(g);
            continue;
        }
        match denies.iter().find(|d| overlaps(&g, d)) {
            Some(d) => dropped.push((g, d.clone())),
            None => kept.push(g),
        }
    }
    (kept, dropped)
}

/// Record a dropped grant: warn once and add the `DroppedGrant` row the lock
/// file carries to `perm list-paths`.
pub(crate) fn record_deny_drops(
    dropped: &[(PathBuf, PathBuf)],
    verb: &str,
    out: &mut Vec<mur_common::agent::DroppedGrant>,
) {
    for (grant, deny) in dropped {
        tracing::warn!(
            grant = %grant.display(),
            deny = %deny.display(),
            verb,
            "filesystem grant overlaps an fs_deny entry; Landlock cannot carve a \
             deny out of a grant, so the whole grant is dropped (#2160)"
        );
        out.push(mur_common::agent::DroppedGrant {
            path: grant.display().to_string(),
            verb: verb.into(),
            reason: format!(
                "overlaps fs_deny {} and cannot be carved (Landlock)",
                deny.display()
            ),
        });
    }
}

/// What a PTY is made of on Linux: the allocator and the slave directory.
const PTY_DEVICE_PATHS: [&str; 2] = ["/dev/ptmx", "/dev/pts"];

/// The first deny that touches a PTY device. The broker hands terminals over
/// as open fds, which no Landlock rule sees, so on Linux such a deny can only
/// be honoured by withholding the grant whole: same either-direction overlap
/// rule as [`partition_against_denies`]. macOS denies the path in SBPL.
pub(crate) fn pty_denied_by(denies: &[PathBuf]) -> Option<&PathBuf> {
    let hits = |d: &Path| {
        PTY_DEVICE_PATHS
            .iter()
            .any(|dev| overlaps(Path::new(dev), d))
    };
    denies.iter().find(|d| {
        // Slaves come and go, so a deny may name one that does not exist yet,
        // through an alias `canonicalize` cannot finish resolving.
        hits(d)
            || match resolve_through_ancestor(d) {
                Some(real) => hits(&real),
                // A `..` that cannot be resolved could end anywhere: withhold.
                None => {
                    d.components().any(|c| c == Component::ParentDir)
                        && std::fs::canonicalize(d).is_err()
                }
            }
    })
}

/// `processes.pty` as this backend can honour it, recording a withheld grant.
pub(crate) fn effective_pty(
    granted: bool,
    denies: &[PathBuf],
    out: &mut Vec<mur_common::agent::DroppedGrant>,
) -> bool {
    let Some(deny) = pty_denied_by(denies).filter(|_| granted) else {
        return granted;
    };
    tracing::warn!(
        deny = %deny.display(),
        "fs_deny covers a PTY device, so processes.pty is withheld"
    );
    out.push(mur_common::agent::DroppedGrant {
        path: deny.display().to_string(),
        verb: mur_common::agent::DroppedGrant::PTY_VERB.into(),
        reason: "fs_deny covers a PTY device, which overrides processes.pty".into(),
    });
    false
}

impl SandboxPolicy {
    /// User `fs_deny` entries the kernel will not enforce because a grant that
    /// survived the build still overlaps them, paired with that grant. On
    /// Linux every grant left at this point is runtime-owned (user grants that
    /// overlapped were dropped by [`partition_against_denies`]), so this is
    /// exactly the set of denies only the tool gate stands behind.
    ///
    /// The runtime's own `SELF_PROTECTED_AGENT_FILES` denies are excluded:
    /// they are not user entries, and their Linux posture is documented on
    /// `LaunchChain` (macOS tier 3 only, plus the tool gate).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn unenforceable_denies(&self) -> Vec<(PathBuf, PathBuf)> {
        let self_home = self.launch_chain.agent_self_home();
        let self_protected: Vec<PathBuf> = SELF_PROTECTED_AGENT_FILES
            .iter()
            .map(|f| self_home.join(f))
            .collect();
        self.fs_deny
            .iter()
            .filter(|d| !self_protected.contains(d))
            .filter_map(|d| {
                self.fs_read
                    .iter()
                    .chain(&self.fs_write)
                    .chain(&self.fs_exec)
                    .find(|g| overlaps(g, d))
                    .map(|g| (d.clone(), g.clone()))
            })
            .collect()
    }

    /// Record every [`Self::unenforceable_denies`] entry as a `deny` row in
    /// `dropped`, so the report says the deny did not reach the kernel rather
    /// than showing it as if it held. Called on the finished policy (after
    /// `build_policy` widened it), Linux only.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn record_unenforceable_denies(&mut self) {
        for (deny, grant) in self.unenforceable_denies() {
            tracing::warn!(
                deny = %deny.display(),
                grant = %grant.display(),
                "fs_deny entry lies inside a runtime-owned grant; Landlock cannot \
                 carve it, so the kernel does NOT enforce it (file tools still \
                 refuse it, shell commands do not) (#2160)"
            );
            self.dropped.push(mur_common::agent::DroppedGrant {
                path: deny.display().to_string(),
                verb: "deny".into(),
                reason: format!(
                    "not enforced by the kernel: inside runtime-owned grant {}, which \
                     Landlock cannot carve; file tools still refuse it, shell commands do not",
                    grant.display()
                ),
            });
        }
    }
}

#[cfg(test)]
#[path = "deny_carve_tests.rs"]
mod tests;
