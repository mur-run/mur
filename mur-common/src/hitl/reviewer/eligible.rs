//! Spec §4: an allowlist. `false` unless every rule holds.

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::rm_parse::rm_operands;
use crate::hitl::RiskTier;

/// The only tier P2 can release (§4 rule 2). `NetworkEgress` is P3.
pub const ELIGIBLE_TIER: RiskTier = RiskTier::Destructive;

/// The only tool P2 can release (§4 rule 2).
const ELIGIBLE_TOOL: &str = "bash";

/// Path components that are HARD-ASK (§4.1): credentials and gate self-modification.
pub const HARD_ASK_COMPONENTS: &[&str] = &[".ssh", "secrets", ".gnupg", ".mur"];
/// Path components with a prefix match (`.env`, `.env.local`, …).
pub const HARD_ASK_PREFIXES: &[&str] = &[".env"];
/// File names that are HARD-ASK wherever they are.
pub const HARD_ASK_NAMES: &[&str] = &["profile.yaml", "entitlements.yaml", "approval_token"];
/// Consecutive components that are HARD-ASK (the gate's own source).
pub const HARD_ASK_SEQUENCES: &[&[&str]] = &[&["mur-common", "src", "hitl"]];

/// The turn's copy-on-write track, as the eligibility check needs to see it.
pub struct TrackRoot<'a> {
    /// Canonical track root. On macOS `/var` → `/private/var` makes a
    /// non-canonical root fail `starts_with`.
    pub root: &'a Path,
    /// Where a relative operand resolves when the call names no `cwd`.
    pub cwd: &'a Path,
    /// `mur_track::turn::SKIP_DIRS`.
    pub skip_dirs: &'a [&'a str],
    /// `mur_track::turn::is_cache_dir`.
    pub is_cache_dir: fn(&Path) -> bool,
}

pub fn reviewer_eligible(
    tool: &str,
    input: &Value,
    static_tier: RiskTier,
    final_tier: RiskTier,
    track: Option<&TrackRoot>,
) -> bool {
    eligible_paths(tool, input, static_tier, final_tier, track).is_some()
}

/// The resolved paths when eligible, for sizing (Task 7) and the checkpoint (PR-2).
///
/// Reads the filesystem (`symlink_metadata`, `canonicalize`, the `CACHEDIR.TAG`
/// read) but holds no hidden state: every input is a parameter.
pub fn eligible_paths(
    tool: &str,
    input: &Value,
    static_tier: RiskTier,
    final_tier: RiskTier,
    track: Option<&TrackRoot>,
) -> Option<Vec<PathBuf>> {
    // Rule 1: nothing raised the tier (layer 3, profile `risk:`, rewrite-after-deny).
    // Rule 2: the tier and tool P2 may release.
    if static_tier != final_tier || static_tier != ELIGIBLE_TIER || tool != ELIGIBLE_TOOL {
        return None;
    }
    // Rule 6: a real track, whatever MUR_TURN_TRACK says.
    let track = track?;
    let cmd = input.get("command")?.as_str()?;
    // §5.1 redaction gate: the model cannot judge an argument it is not shown.
    if crate::redact::redact_secrets(cmd) != cmd || crate::redact::redact_credentials(cmd) != cmd {
        return None;
    }
    // Rule 3: complete parse.
    let operands = rm_operands(cmd)?;
    let cwd = match input.get("cwd").and_then(Value::as_str) {
        Some(c) => PathBuf::from(c),
        None => track.cwd.to_path_buf(),
    };
    // Compare like with like: `std::fs::canonicalize` on Windows returns a
    // `\\?\` verbatim path, while the runtime hands over a root with that
    // prefix stripped (`mur_track::turn::canonicalize`). Canonicalizing the
    // root here too makes both sides the same shape on every platform.
    let real_root = std::fs::canonicalize(track.root).ok()?;
    operands
        .iter()
        .map(|op| resolve_inside(&cwd.join(op), track, &real_root))
        .collect()
}

/// Rules 4 and 5 for one operand. `real_root` is `track.root` through
/// `std::fs::canonicalize`, the same call `existing_prefix` makes.
fn resolve_inside(p: &Path, track: &TrackRoot, real_root: &Path) -> Option<PathBuf> {
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let rel = p.strip_prefix(track.root).ok()?;
    if rel.as_os_str().is_empty() {
        return None; // the track root itself
    }
    let names: Vec<&str> = rel
        .components()
        .map(|c| match c {
            Component::Normal(n) => n.to_str(),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let mut at = track.root.to_path_buf();
    // Once a component does not exist, the rest is lexical: there is nothing
    // on disk to be a symlink or a cache dir, but the name checks still apply.
    let mut on_disk = true;
    for (i, name) in names.iter().enumerate() {
        if track.skip_dirs.contains(name) || hard_ask_name(name) || hard_ask_sequence(&names, i) {
            return None;
        }
        at.push(name);
        if !on_disk {
            continue;
        }
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() => return None,
            Ok(m) if m.is_dir() && (track.is_cache_dir)(&at) => return None,
            Ok(_) => {}
            Err(_) => on_disk = false,
        }
    }
    let real_prefix = existing_prefix(&at)?;
    real_prefix.starts_with(real_root).then_some(at)
}

fn hard_ask_name(n: &str) -> bool {
    HARD_ASK_COMPONENTS.contains(&n)
        || HARD_ASK_NAMES.contains(&n)
        || HARD_ASK_PREFIXES.iter().any(|p| n.starts_with(p))
}

fn hard_ask_sequence(names: &[&str], i: usize) -> bool {
    HARD_ASK_SEQUENCES.iter().any(|s| names[i..].starts_with(s))
}

/// `realpath` of the longest existing ancestor of `p`.
fn existing_prefix(p: &Path) -> Option<PathBuf> {
    p.ancestors().find_map(|a| std::fs::canonicalize(a).ok())
}
