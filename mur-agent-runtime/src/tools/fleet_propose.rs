//! Built-in `fleet_propose` tool (#2994): let an agent ask for a `fleet.yaml`
//! change it may not make.
//!
//! `~/.mur/fleets/` is read-only to agents — the file holds the roster,
//! limits, standing HITL approvals and the stop switch. An agent maintaining a
//! fleet used to print a shell one-liner for the user to paste. Now it writes
//! the whole proposed file into its own home; `mur fleet proposal accept`
//! shows the user a diff and applies it.
//!
//! The proposal is checked here with the same parser a run loads with, so an
//! agent learns at once that its file is broken instead of telling the user a
//! change is pending that can never be accepted.

use crate::tools::{ToolDef, ToolError, ToolExecutor, ToolOutput};
use mur_common::fleet_proposal::{
    FLEET_PROPOSAL_DIR, FLEET_PROPOSE_TOOL, FleetProposal, check_identity, content_sha256,
    fleet_yaml_path, parse_fleet,
};
use std::path::Path;

pub const FLEET_PROPOSE: &str = FLEET_PROPOSE_TOOL;

pub struct FleetProposeTool {
    pub mur_home: std::path::PathBuf,
    pub agent_home: std::path::PathBuf,
    pub agent_name: String,
}

#[async_trait::async_trait]
impl ToolExecutor for FleetProposeTool {
    fn name(&self) -> &str {
        FLEET_PROPOSE
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: FLEET_PROPOSE.into(),
            description: "Propose a change to a fleet's fleet.yaml for the user to review. Agents \
cannot write ~/.mur/fleets/, so use this instead of printing a shell or sed command for the user \
to paste. Read the current fleet.yaml first, then pass the WHOLE new file. It is checked with the \
same loader a fleet run uses; nothing changes until the user runs `mur fleet proposal accept`, so \
say that you have proposed the change, not that it is made."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["fleet", "fleet_yaml"],
                "properties": {
                    "fleet": {
                        "type": "string",
                        "description": "Fleet name, e.g. \"deep-research\""
                    },
                    "fleet_yaml": {
                        "type": "string",
                        "description": "The complete proposed fleet.yaml, not a diff or a fragment. Keep the fleet's name and channel_id unchanged."
                    },
                    "reason": {
                        "type": "string",
                        "description": "One or two sentences: what the change does and why. Shown to the reviewer above the diff."
                    }
                }
            }),
        }
    }

    async fn execute(&self, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let field = |k: &str| -> Option<String> {
            input
                .get(k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        };
        let fleet = field("fleet")
            .map(|s| s.trim().to_string())
            .ok_or_else(|| ToolError::InvalidInput("provide `fleet` — the fleet name".into()))?;
        let fleet_yaml = field("fleet_yaml").ok_or_else(|| {
            ToolError::InvalidInput("provide `fleet_yaml` — the whole proposed file".into())
        })?;
        let path = fleet_yaml_path(&self.mur_home, &fleet).map_err(ToolError::InvalidInput)?;
        let current_raw = std::fs::read_to_string(&path).map_err(|e| {
            ToolError::InvalidInput(format!(
                "fleet '{fleet}' has no fleet.yaml at {} ({e}). A proposal changes an existing \
                 fleet; creating one is `mur fleet create`.",
                path.display()
            ))
        })?;
        if current_raw == fleet_yaml {
            return Err(ToolError::InvalidInput(
                "`fleet_yaml` is identical to the current file — nothing to propose".into(),
            ));
        }
        let current = parse_fleet(&current_raw, &fleet).map_err(|e| {
            ToolError::Execution(format!(
                "the current fleet.yaml does not load ({e}); the user has to fix it by hand"
            ))
        })?;
        let proposed = parse_fleet(&fleet_yaml, &fleet).map_err(|e| {
            ToolError::InvalidInput(format!(
                "the proposed fleet.yaml would not load, so it cannot be accepted: {e}"
            ))
        })?;
        check_identity(&current, &proposed).map_err(ToolError::InvalidInput)?;

        let proposal = FleetProposal {
            fleet: fleet.clone(),
            base_sha256: content_sha256(current_raw.as_bytes()),
            fleet_yaml,
            reason: field("reason").map(|s| s.trim().to_string()),
            reply_to: crate::task_runner::origin_channel::current(),
            proposed_at: chrono::Utc::now().to_rfc3339(),
        };
        let id = proposal.id();
        let dir = self.agent_home.join(FLEET_PROPOSAL_DIR);
        ensure_real_dir(&dir)?;
        // One live proposal per fleet from this agent: a revision replaces the
        // draft it revises, so the reviewer never accepts a superseded one.
        supersede(&dir, &fleet, &id);
        let body = serde_yaml_ng::to_string(&proposal)
            .map_err(|e| ToolError::Execution(format!("serialise proposal: {e}")))?;
        write_no_follow(&dir, &format!("{id}.yaml"), body.as_bytes())?;

        Ok(format!(
            "Proposed a change to fleet '{fleet}' ({id}). This is a PROPOSAL — nothing changed. \
             The user reviews the diff with:\n    mur fleet proposal show {agent} {id}\nand \
             applies it with:\n    mur fleet proposal accept {agent} {id}\nSay that you have \
             proposed the change, not that it is made.",
            agent = self.agent_name
        )
        .into())
    }
}

/// Create `dir` if missing and refuse it when it is a symlink. The agent owns
/// its home and can plant links there; the runtime writes with more reach
/// than the agent, so it must not follow one out of the proposal directory.
fn ensure_real_dir(dir: &Path) -> Result<(), ToolError> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_symlink() => Err(ToolError::Execution(format!(
            "{} is a symlink; proposals are only written to a real directory",
            dir.display()
        ))),
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(ToolError::Execution(format!(
            "{} exists and is not a directory",
            dir.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir_all(dir)
            .map_err(|e| ToolError::Execution(format!("create proposal dir: {e}"))),
        Err(e) => Err(ToolError::Execution(format!("inspect proposal dir: {e}"))),
    }
}

/// Write `name` in `dir` without following anything already at that path:
/// the bytes go to a freshly created (`O_EXCL`) temp file, which is then
/// renamed over the name — a rename replaces a planted symlink itself, never
/// the file it points at.
fn write_no_follow(dir: &Path, name: &str, body: &[u8]) -> Result<(), ToolError> {
    use std::io::Write;
    let err = |e: std::io::Error| ToolError::Execution(format!("write proposal: {e}"));
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(err)?;
    tmp.write_all(body).map_err(err)?;
    tmp.persist(dir.join(name)).map_err(|e| err(e.error))?;
    Ok(())
}

/// Remove this agent's earlier proposals for `fleet`. Best-effort: a file
/// that cannot be read is left for the user to decline, never deleted on a
/// guess, and a failure here must not lose the new proposal.
fn supersede(dir: &Path, fleet: &str, keep_id: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "yaml")
            || p.file_stem().is_some_and(|s| s == keep_id)
            || e.file_type().is_ok_and(|t| !t.is_file())
        {
            continue;
        }
        let same_fleet = std::fs::read_to_string(&p)
            .ok()
            .and_then(|b| serde_yaml_ng::from_str::<FleetProposal>(&b).ok())
            .is_some_and(|old| old.fleet == fleet);
        if same_fleet {
            let _ = std::fs::remove_file(&p);
        }
    }
}

#[cfg(test)]
#[path = "fleet_propose_tests.rs"]
mod tests;
