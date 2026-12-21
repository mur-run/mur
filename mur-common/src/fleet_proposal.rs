//! A `fleet.yaml` change an agent asked for and a person has not yet accepted
//! (#2994).
//!
//! An agent may not write `~/.mur/fleets/` — the file carries the roster,
//! limits, standing HITL approvals and the stop switch. Before this, an agent
//! maintaining a fleet could only print a shell one-liner for the user to
//! paste, so the user approved a regex instead of a diff and nothing loaded
//! the result before it replaced the file.
//!
//! Now the agent writes a proposal into its own home (which it may write), and
//! `mur fleet proposal accept` applies it. Both sides parse and validate the
//! proposed file with [`parse_fleet`], the same function `load_fleet` uses, so
//! what the tool admits and what a run will load cannot drift apart.

use serde::{Deserialize, Serialize};

use crate::fleet::Fleet;

/// Directory in an agent's home holding its pending fleet proposals,
/// `<agent_home>/fleet-proposals/<id>.yaml`.
pub const FLEET_PROPOSAL_DIR: &str = "fleet-proposals";

/// Name of the runtime built-in that writes a proposal.
pub const FLEET_PROPOSE_TOOL: &str = "fleet_propose";

/// Directory inside a fleet's definition dir that keeps the versions an
/// accepted proposal replaced, `~/.mur/fleets/<name>/history/`.
pub const FLEET_HISTORY_DIR: &str = "history";

/// How many replaced versions `history/` keeps per fleet; older ones go.
pub const FLEET_HISTORY_KEEP: usize = 20;

/// Hex digits of the content hash used as a proposal id.
const PROPOSAL_ID_LEN: usize = 12;

/// A proposed replacement for one fleet's `fleet.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FleetProposal {
    pub fleet: String,
    /// SHA-256 of the `fleet.yaml` bytes the proposal was made against.
    /// Accept refuses when the file on disk no longer hashes to this.
    pub base_sha256: String,
    /// The whole proposed file, verbatim — comments and layout included,
    /// since that text is what gets written.
    pub fleet_yaml: String,
    /// Why the agent wants the change, in its own words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The conversation the proposal was made in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub proposed_at: String,
}

impl FleetProposal {
    /// The id this proposal's content hashes to. Accept recomputes it and
    /// refuses a mismatch, so a file edited after the user reviewed it cannot
    /// be applied under the id they reviewed.
    pub fn id(&self) -> String {
        proposal_id(&self.fleet, &self.base_sha256, &self.fleet_yaml)
    }
}

/// Content-derived proposal id.
pub fn proposal_id(fleet: &str, base_sha256: &str, fleet_yaml: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [fleet, base_sha256, fleet_yaml] {
        h.update(part.as_bytes());
        h.update(b"\0");
    }
    hex::encode(h.finalize())[..PROPOSAL_ID_LEN].to_string()
}

/// Whether `s` has the exact shape [`proposal_id`] produces. Anything else —
/// a typed argument, a file stem — is refused before it names a path.
pub fn is_proposal_id(s: &str) -> bool {
    s.len() == PROPOSAL_ID_LEN && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `<mur_home>/fleets/<fleet>/fleet.yaml`, after checking the name is a
/// fleet name and not a path. The one place both the tool and the CLI build
/// it, so neither can join an unchecked name.
pub fn fleet_yaml_path(
    mur_home: &std::path::Path,
    fleet: &str,
) -> Result<std::path::PathBuf, String> {
    if !crate::fleet::valid_fleet_name(fleet) {
        return Err(format!(
            "invalid fleet name {fleet:?}: lowercase letters, digits, '-' or '_'"
        ));
    }
    Ok(mur_home
        .join(crate::paths::FLEETS)
        .join(fleet)
        .join("fleet.yaml"))
}

/// SHA-256 of `bytes`, lowercase hex.
pub fn content_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// Parse `raw` as the `fleet.yaml` of fleet `name` and run the load-time
/// checks: the HITL grant cap and the procedure validation. Shared by
/// `load_fleet` and the proposal path.
pub fn parse_fleet(raw: &str, name: &str) -> Result<Fleet, String> {
    let fleet: Fleet =
        serde_yaml::from_str(raw).map_err(|e| format!("parse fleet '{name}': {e}"))?;
    // Reject a policy that grants more than config is allowed to grant, at
    // the moment a run would trust it.
    if let Some(h) = &fleet.hitl {
        h.validate()?;
    }
    // An unknown member or a `parallel:` that would silently override a
    // hand-written procedure fails at load, loudly.
    fleet
        .validate_procedure()
        .map_err(|e| format!("fleet '{name}': {e}"))?;
    Ok(fleet)
}

/// Checks a proposal must pass beyond loading: it may not rename the fleet or
/// move it to another channel. Both are identities other state is keyed on
/// (the directory, the signed channel), so they change through `mur fleet`
/// commands, never through an edit.
pub fn check_identity(current: &Fleet, proposed: &Fleet) -> Result<(), String> {
    if proposed.name != current.name {
        return Err(format!(
            "a proposal may not rename fleet '{}' (to '{}')",
            current.name, proposed.name
        ));
    }
    if proposed.channel_id != current.channel_id {
        return Err(format!(
            "a proposal may not move fleet '{}' from channel '{}' to '{}'",
            current.name, current.channel_id, proposed.channel_id
        ));
    }
    Ok(())
}

/// Top-level fields a proposal changes that decide who acts, what they may
/// do without asking, or how much they may spend. The reviewer is shown these
/// apart from the diff, and accepting them takes an explicit flag.
pub fn sensitive_changes(current: &Fleet, proposed: &Fleet) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut check = |field: &'static str, changed: bool| {
        if changed {
            out.push(field);
        }
    };
    check("members", current.members != proposed.members);
    check("router", current.router != proposed.router);
    check("limits", current.limits != proposed.limits);
    // `loop:` carries the legacy budget/deadline that `limits_or_legacy`
    // falls back to, and its `trigger` decides whether the daemon runs the
    // fleet unasked.
    check("loop", current.loop_cfg != proposed.loop_cfg);
    check("hitl", current.hitl != proposed.hitl);
    check("parallel", current.parallel != proposed.parallel);
    check(
        "requires_programs",
        current.requires_programs != proposed.requires_programs,
    );
    out
}

#[cfg(test)]
#[path = "fleet_proposal_tests.rs"]
mod tests;
