//! Spec §4: an allowlist. `false` unless every rule holds.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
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

/// Which §4 rule excluded an in-scope call: the first one that failed, in
/// the order the checks run. A new variant is a proto-visible change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IneligibleReason {
    HookAsked,
    IntentRaised,
    ExplicitAskRule,
    DenialHeld,
    TierRaised,
    NoTrack,
    TrackUnresolvable,
    NoCommand,
    InputRedacted,
    UnparsedCommand,
    OutsideTrack,
    HardAskPath,
    SkipDir,
    Symlink,
    CacheDir,
}

impl IneligibleReason {
    /// The wire / log code, e.g. `unparsed_command`.
    pub fn code(self) -> &'static str {
        match self {
            Self::HookAsked => "hook_asked",
            Self::IntentRaised => "intent_raised",
            Self::ExplicitAskRule => "explicit_ask_rule",
            Self::DenialHeld => "denial_held",
            Self::TierRaised => "tier_raised",
            Self::NoTrack => "no_track",
            Self::TrackUnresolvable => "track_unresolvable",
            Self::NoCommand => "no_command",
            Self::InputRedacted => "input_redacted",
            Self::UnparsedCommand => "unparsed_command",
            Self::OutsideTrack => "outside_track",
            Self::HardAskPath => "hard_ask_path",
            Self::SkipDir => "skip_dir",
            Self::Symlink => "symlink",
            Self::CacheDir => "cache_dir",
        }
    }
}

/// Where a call stands with the reviewer (shadow-skip spec §6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eligibility {
    /// Every §4 rule holds; the resolved paths.
    Eligible(Vec<PathBuf>),
    /// In scope, excluded by the named rule.
    NotEligible(IneligibleReason),
    /// Not a static-`Destructive` `bash` call: the reviewer never looks at it,
    /// so there is no reason to record.
    OutOfScope,
}

/// Shadow-skip spec §3: the population §4 rule 2 draws from. Judged on the
/// *static* tier, so a call raised into `Destructive` stays out of scope.
pub fn in_reviewer_scope(tool: &str, static_tier: RiskTier) -> bool {
    static_tier == ELIGIBLE_TIER && tool == ELIGIBLE_TOOL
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
    match classify_eligibility(tool, input, static_tier, final_tier, track) {
        Eligibility::Eligible(p) => Some(p),
        _ => None,
    }
}

/// `eligible_paths` with the failing rule named. Checks run in a fixed
/// order and the first failure wins; the order is part of the contract.
pub fn classify_eligibility(
    tool: &str,
    input: &Value,
    static_tier: RiskTier,
    final_tier: RiskTier,
    track: Option<&TrackRoot>,
) -> Eligibility {
    // Rule 2: the tier and tool P2 may release.
    if !in_reviewer_scope(tool, static_tier) {
        return Eligibility::OutOfScope;
    }
    match paths_or_reason(input, static_tier, final_tier, track) {
        Ok(p) => Eligibility::Eligible(p),
        Err(r) => Eligibility::NotEligible(r),
    }
}

/// The shadow-skip `detail` for a call [`classify_eligibility`] named
/// [`IneligibleReason::UnparsedCommand`]: which segment head, flag or
/// construct stopped the parse (e.g. `segment_head:cd`). `None` for any other
/// call. Audit only: nothing decides on it.
///
/// Only meaningful after that verdict. By then the redaction gate has passed,
/// and the code is drawn from a bounded vocabulary, never a raw word.
pub fn unparsed_detail(input: &Value) -> Option<String> {
    let cmd = input.get("command").and_then(Value::as_str)?;
    rm_operands(cmd).err().map(|f| f.code())
}

/// Where a relative operand of this call resolves: its own `cwd`, else the
/// turn's. One function, so the reviewer is told the directory the check used.
pub fn operand_cwd(input: &Value, turn_cwd: &Path) -> PathBuf {
    match input.get("cwd").and_then(Value::as_str) {
        Some(c) => PathBuf::from(c),
        None => turn_cwd.to_path_buf(),
    }
}

fn paths_or_reason(
    input: &Value,
    static_tier: RiskTier,
    final_tier: RiskTier,
    track: Option<&TrackRoot>,
) -> Result<Vec<PathBuf>, IneligibleReason> {
    use IneligibleReason as R;
    // Rule 1: nothing raised the tier (layer 3, profile `risk:`, rewrite-after-deny).
    if static_tier != final_tier {
        return Err(R::TierRaised);
    }
    // Rule 6: a real track, whatever MUR_TURN_TRACK says.
    let track = track.ok_or(R::NoTrack)?;
    let cmd = input
        .get("command")
        .and_then(Value::as_str)
        .ok_or(R::NoCommand)?;
    // §5.1 redaction gate: the model cannot judge an argument it is not shown.
    if crate::redact::redact_secrets(cmd) != cmd || crate::redact::redact_credentials(cmd) != cmd {
        return Err(R::InputRedacted);
    }
    // Rule 3: complete parse.
    let operands = rm_operands(cmd).map_err(|_| R::UnparsedCommand)?;
    let cwd = operand_cwd(input, track.cwd);
    // Compare like with like: `std::fs::canonicalize` on Windows returns a
    // `\\?\` verbatim path, while the runtime hands over a root with that
    // prefix stripped (`mur_track::turn::canonicalize`). Canonicalizing the
    // root here too makes both sides the same shape on every platform.
    let real_root = std::fs::canonicalize(track.root).map_err(|_| R::TrackUnresolvable)?;
    operands
        .iter()
        .map(|op| resolve_inside(&cwd.join(op), track, &real_root))
        .collect()
}

/// Rules 4 and 5 for one operand. `real_root` is `track.root` through
/// `std::fs::canonicalize`, the same call `existing_prefix` makes.
fn resolve_inside(
    p: &Path,
    track: &TrackRoot,
    real_root: &Path,
) -> Result<PathBuf, IneligibleReason> {
    use IneligibleReason as R;
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(R::OutsideTrack);
    }
    let rel = p.strip_prefix(track.root).map_err(|_| R::OutsideTrack)?;
    if rel.as_os_str().is_empty() {
        return Err(R::OutsideTrack); // the track root itself
    }
    let names: Vec<&str> = rel
        .components()
        .map(|c| match c {
            Component::Normal(n) => n.to_str(),
            _ => None,
        })
        .collect::<Option<_>>()
        .ok_or(R::OutsideTrack)?;
    let mut at = track.root.to_path_buf();
    // Once a component does not exist, the rest is lexical: there is nothing
    // on disk to be a symlink or a cache dir, but the name checks still apply.
    let mut on_disk = true;
    for (i, name) in names.iter().enumerate() {
        if track.skip_dirs.contains(name) {
            return Err(R::SkipDir);
        }
        if hard_ask_name(name) || hard_ask_sequence(&names, i) {
            return Err(R::HardAskPath);
        }
        at.push(name);
        if !on_disk {
            continue;
        }
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() => return Err(R::Symlink),
            Ok(m) if m.is_dir() && (track.is_cache_dir)(&at) => return Err(R::CacheDir),
            Ok(_) => {}
            Err(_) => on_disk = false,
        }
    }
    let real_prefix = existing_prefix(&at).ok_or(R::OutsideTrack)?;
    if real_prefix.starts_with(real_root) {
        Ok(at)
    } else {
        Err(R::OutsideTrack)
    }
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
