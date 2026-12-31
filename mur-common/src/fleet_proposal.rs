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

use crate::fleet::{Fleet, FleetLoop};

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

/// Largest proposal file, in bytes. The file lives in the agent's own home, so
/// its size is the agent's choice; readers stop here instead of loading
/// whatever is there, and `fleet_propose` refuses to write more. Far above any
/// real `fleet.yaml`, which runs to tens of kilobytes.
pub const FLEET_PROPOSAL_MAX_BYTES: usize = 1024 * 1024;

/// Most proposal files read from one agent's directory, old-format ones
/// included. The agent can put any number there; `fleet_propose` keeps one per
/// fleet, so this is also how many fleets one agent can have proposals for.
pub const FLEET_PROPOSAL_MAX_FILES: usize = 64;

/// Hex digits of the content hash used as a proposal id: 128 bits. The id is
/// what the reviewer approves and what accept re-derives from the file, so it
/// must resist an agent that grinds two different files onto one id (a 48-bit
/// id falls to a birthday search; 128 bits does not).
const PROPOSAL_ID_LEN: usize = 32;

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

/// Read a proposal file's text, or `None` when it is larger than
/// [`FLEET_PROPOSAL_MAX_BYTES`]. The bound is on the bytes read, not on the
/// file's metadata: the agent can grow the file after any check. At most one
/// byte past the limit is read.
pub fn read_proposal_text(r: impl std::io::Read) -> std::io::Result<Option<String>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    r.take(FLEET_PROPOSAL_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > FLEET_PROPOSAL_MAX_BYTES {
        return Ok(None);
    }
    // Decoded only after the size check: a cut inside a character must read
    // as too large, not as invalid text.
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The proposal files in one agent's directory, by name only.
#[derive(Debug, PartialEq, Eq)]
pub struct ProposalFiles {
    /// Ids to read, sorted: at most [`FLEET_PROPOSAL_MAX_FILES`].
    pub ids: Vec<String>,
    /// How many more there are.
    pub unread: usize,
}

/// The id in a proposal file's name, current or old format; `None` for any
/// other name.
pub fn proposal_file_id(name: &str) -> Option<&str> {
    name.strip_suffix(".yaml")
        .filter(|id| is_proposal_id(id) || is_legacy_proposal_id(id))
}

/// List `dir`'s proposal files, leaving out the id `except`. Only regular files
/// count: a link or directory with a proposal's name can be neither read nor
/// declined, so it must not use up the limit. Past the limit
/// the lowest ids are kept, so the same directory always gives the same
/// answer, and the rest are only counted. Every entry is visited, but never
/// more than the limit is held.
pub fn proposal_files(
    dir: &crate::pinned_dir::PinnedDir,
    except: Option<&str>,
) -> std::io::Result<ProposalFiles> {
    let mut ids = std::collections::BTreeSet::new();
    let mut unread = 0;
    dir.for_each_entry(|name, regular| {
        let Some(id) = proposal_file_id(name).filter(|id| regular && Some(*id) != except) else {
            return;
        };
        ids.insert(id.to_owned());
        if ids.len() > FLEET_PROPOSAL_MAX_FILES {
            ids.pop_last();
            unread += 1;
        }
    })?;
    Ok(ProposalFiles {
        ids: ids.into_iter().collect(),
        unread,
    })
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

/// Hex digits of a proposal id written before ids grew to
/// [`PROPOSAL_ID_LEN`] (#3025). Such a file cannot be reviewed — its id no
/// longer matches what accept re-derives — but it is still recognised, so the
/// user is told to re-propose or discard it instead of it vanishing.
const LEGACY_PROPOSAL_ID_LEN: usize = 12;

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `s` is a proposal id from before #3025 (12 lowercase hex digits).
pub fn is_legacy_proposal_id(s: &str) -> bool {
    s.len() == LEGACY_PROPOSAL_ID_LEN && is_lower_hex(s)
}

/// Whether `s` has the exact shape [`proposal_id`] produces. Anything else —
/// a typed argument, a file stem — is refused before it names a path.
pub fn is_proposal_id(s: &str) -> bool {
    s.len() == PROPOSAL_ID_LEN && is_lower_hex(s)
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
    // A file that names another fleet never loads: saving it would write that
    // other fleet's file without its lock, and accepting a proposal for it
    // would install a definition `load_fleet` refuses. Checked here so every
    // reader — runs, the tool, review and accept — refuses it alike.
    if fleet.name != name {
        return Err(format!(
            "fleet.yaml names fleet '{}', not '{name}': fix the `name:` line or the directory",
            fleet.name
        ));
    }
    Ok(fleet)
}

/// Checks a proposal must pass beyond loading: it may not rename the fleet,
/// move it to another channel, or change who is in it. All three are mirrored
/// in other state (the directory, the signed channel and its participant
/// list), so they change through `mur fleet` commands that update both sides,
/// never through an edit of `fleet.yaml` alone. Reordering members is fine:
/// the channel holds a set.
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
    let set = |f: &Fleet| {
        f.members
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    };
    let (before, after) = (set(current), set(proposed));
    if before != after {
        let added: Vec<&str> = after.difference(&before).map(String::as_str).collect();
        let removed: Vec<&str> = before.difference(&after).map(String::as_str).collect();
        let mut cmds = Vec::new();
        if !added.is_empty() {
            cmds.push(format!(
                "mur fleet add {} {}",
                current.name,
                added.join(",")
            ));
        }
        if !removed.is_empty() {
            cmds.push(format!(
                "mur fleet remove {} {}",
                current.name,
                removed.join(",")
            ));
        }
        return Err(format!(
            "a proposal may not change who is in fleet '{}' — the signed channel's \
             participants must change with it. Ask the user to run `{}`, then propose the \
             rest against the updated file",
            current.name,
            cmds.join("` and `")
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
    check("hitl", current.hitl != proposed.hitl);
    check("parallel", current.parallel != proposed.parallel);
    check(
        "requires_programs",
        current.requires_programs != proposed.requires_programs,
    );
    // `loop:` carries the legacy budget/deadline that `limits_or_legacy`
    // falls back to, and its `trigger` decides whether the daemon runs the
    // fleet unasked.
    check(
        "loop",
        loop_spend_changed(&current.loop_cfg, &proposed.loop_cfg),
    );
    out
}

/// `loop.trigger` decides whether the daemon starts runs on a schedule with
/// no one asking, and a fleet without `limits:` derives its autorun cap from
/// `loop:`, so the trigger, iteration cap, budget and deadline are limits in
/// all but name.
/// `done_when`, `min_synthesis_chars` and `max_unsourced_reports` only tune
/// convergence, so editing them alone is not a spend change, with one
/// exception: the daemon starts a scheduled fleet only when its `done_when` can
/// be checked (#3312), so on such a fleet that edit can switch the schedule on.
/// Every trigger but `manual` counts as one, so an unknown value is reviewed.
fn loop_spend_changed(current: &Option<FleetLoop>, proposed: &Option<FleetLoop>) -> bool {
    match (current, proposed) {
        (None, None) => false,
        (Some(a), Some(b)) => {
            a.trigger != b.trigger
                || a.max_iterations != b.max_iterations
                || a.budget_usd != b.budget_usd
                || a.deadline != b.deadline
                || (b.trigger != "manual" && a.done_when != b.done_when)
        }
        _ => true,
    }
}

/// Fixtures for the size limit, shared by the tests of every reader.
#[cfg(any(test, feature = "test-support"))]
#[path = "fleet_proposal_testing.rs"]
pub mod testing;

#[cfg(test)]
#[path = "fleet_proposal_tests.rs"]
mod tests;
