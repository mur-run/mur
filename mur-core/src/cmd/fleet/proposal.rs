//! `mur fleet proposal` — review and apply the `fleet.yaml` changes agents
//! proposed with `fleet_propose` (#2994).
//!
//! An agent's sandbox cannot write `~/.mur/fleets/`, and neither can a
//! `mur fleet proposal accept` it runs from its own bash: accepting is the
//! owner's act by construction, not by a check here.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use mur_common::fleet::Fleet;
use mur_common::fleet_proposal::{
    FLEET_HISTORY_DIR, FLEET_HISTORY_KEEP, FLEET_PROPOSAL_DIR, FleetProposal, check_identity,
    content_sha256, parse_fleet, sensitive_changes,
};

use super::store;

/// One proposal file found on disk.
pub struct Found {
    pub agent: String,
    pub id: String,
    pub proposal: FleetProposal,
}

fn proposal_dir(mur_home: &Path, agent: &str) -> PathBuf {
    mur_home
        .join(mur_common::paths::AGENTS)
        .join(agent)
        .join(FLEET_PROPOSAL_DIR)
}

/// Proposals left by `agent`, or by every agent when `None`, oldest first.
/// A file that does not parse is skipped: it cannot be reviewed, and
/// `decline` removes it by id.
pub fn find(mur_home: &Path, agent: Option<&str>) -> Vec<Found> {
    let agents: Vec<String> = match agent {
        Some(a) => vec![a.to_string()],
        None => std::fs::read_dir(mur_home.join(mur_common::paths::AGENTS))
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default(),
    };
    let mut out = Vec::new();
    for agent in agents {
        let Ok(rd) = std::fs::read_dir(proposal_dir(mur_home, &agent)) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "yaml") {
                continue;
            }
            let Some(id) = p.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            let parsed = std::fs::read_to_string(&p)
                .ok()
                .and_then(|b| serde_yaml_ng::from_str::<FleetProposal>(&b).ok());
            if let Some(proposal) = parsed {
                out.push(Found {
                    agent: agent.clone(),
                    id,
                    proposal,
                });
            }
        }
    }
    out.sort_by(|a, b| a.proposal.proposed_at.cmp(&b.proposal.proposed_at));
    out
}

fn get(mur_home: &Path, agent: &str, id: &str) -> Result<Found> {
    find(mur_home, Some(agent))
        .into_iter()
        .find(|f| f.id == id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no fleet proposal {id:?} from agent '{agent}' — see `mur fleet proposal list`"
            )
        })
}

/// Everything a reviewer is told about one proposal, and what accept checks.
pub struct Review {
    current_raw: String,
    proposed: std::result::Result<Fleet, String>,
    /// `Some(reason)` when the proposal can never be accepted as it stands.
    blocker: Option<String>,
    sensitive: Vec<&'static str>,
}

/// Judge `found` against the fleet on disk now.
pub fn review(mur_home: &Path, found: &Found) -> Result<Review> {
    let p = &found.proposal;
    let current_raw = std::fs::read_to_string(store::fleet_path(mur_home, &p.fleet))
        .with_context(|| format!("read fleet '{}'", p.fleet))?;
    let current = store::load_fleet(mur_home, &p.fleet)?;
    let proposed = parse_fleet(&p.fleet_yaml, &p.fleet);
    let mut sensitive = Vec::new();
    let blocker = if p.id() != found.id {
        // The id is a hash of the content: a mismatch means the file was
        // edited after the agent wrote it.
        Some("the proposal file was changed after it was written".to_string())
    } else if content_sha256(current_raw.as_bytes()) != p.base_sha256 {
        Some(format!(
            "fleet.yaml changed since this was proposed — ask '{}' for a fresh proposal",
            found.agent
        ))
    } else {
        match &proposed {
            Err(e) => Some(format!("the proposed file does not load: {e}")),
            Ok(new) => {
                sensitive = sensitive_changes(&current, new);
                check_identity(&current, new).err()
            }
        }
    };
    Ok(Review {
        current_raw,
        proposed,
        blocker,
        sensitive,
    })
}

pub fn cmd_list(mur_home: &Path, agent: Option<&str>) -> Result<()> {
    let found = find(mur_home, agent);
    if found.is_empty() {
        println!("no pending fleet proposals");
        return Ok(());
    }
    for f in &found {
        let p = &f.proposal;
        println!(
            "{}  {}  fleet '{}'  {}",
            f.id, f.agent, p.fleet, p.proposed_at
        );
        if let Some(r) = &p.reason {
            println!("      {r}");
        }
    }
    println!("\nreview one with: mur fleet proposal show <agent> <id>");
    Ok(())
}

pub fn cmd_show(mur_home: &Path, agent: &str, id: &str) -> Result<()> {
    let found = get(mur_home, agent, id)?;
    let r = review(mur_home, &found)?;
    write_review(&found, &r, &mut std::io::stdout())?;
    Ok(())
}

/// The review text: who, why, what is blocked or sensitive, lint warnings,
/// then the unified diff. Split out so tests read exactly what is printed.
pub fn write_review(found: &Found, r: &Review, out: &mut dyn Write) -> std::io::Result<()> {
    let p = &found.proposal;
    writeln!(
        out,
        "proposal {} from '{}' for fleet '{}'",
        found.id, found.agent, p.fleet
    )?;
    writeln!(out, "proposed at {}", p.proposed_at)?;
    if let Some(reason) = &p.reason {
        writeln!(out, "reason: {reason}")?;
    }
    if let Some(b) = &r.blocker {
        writeln!(out, "\nCANNOT BE ACCEPTED: {b}")?;
    }
    if !r.sensitive.is_empty() {
        writeln!(
            out,
            "\nchanges {} — who acts, what runs without asking, or what it may spend. \
             Accepting needs --allow-sensitive.",
            r.sensitive.join(", ")
        )?;
    }
    if let Ok(new) = &r.proposed {
        let mut lint = Vec::new();
        super::step_refs_warn::write_undeclared_step_refs(new, &mut lint);
        if !lint.is_empty() {
            writeln!(out)?;
            out.write_all(&lint)?;
        }
    }
    writeln!(out)?;
    let diff = similar::TextDiff::from_lines(&r.current_raw, &p.fleet_yaml);
    write!(
        out,
        "{}",
        diff.unified_diff()
            .context_radius(3)
            .header("fleet.yaml (current)", "fleet.yaml (proposed)")
    )?;
    Ok(())
}

pub fn cmd_accept(mur_home: &Path, agent: &str, id: &str, allow_sensitive: bool) -> Result<()> {
    let found = get(mur_home, agent, id)?;
    let r = review(mur_home, &found)?;
    let fleet = &found.proposal.fleet;
    if let Some(b) = r.blocker {
        bail!("not accepted: {b}");
    }
    if !r.sensitive.is_empty() && !allow_sensitive {
        bail!(
            "not accepted: this proposal changes {} — review it with `mur fleet proposal show \
             {agent} {id}` and rerun accept with --allow-sensitive",
            r.sensitive.join(", ")
        );
    }
    // A paused run resumes by reloading fleet.yaml, so swapping it now would
    // change a run midway. A live run loaded it at start and is unaffected.
    if let Some(pause) = super::control::pause_request(mur_home, fleet) {
        bail!(
            "not accepted: fleet '{fleet}' has a paused run ({}) that would resume on the new \
             definition — finish it (`mur fleet resume {fleet}`) or discard it \
             (`mur fleet stop {fleet}`) first",
            pause.run_id
        );
    }
    let kept = apply(mur_home, fleet, &r.current_raw, &found.proposal.fleet_yaml)?;
    std::fs::remove_file(proposal_dir(mur_home, agent).join(format!("{id}.yaml")))
        .with_context(|| format!("remove proposal {id}"))?;
    println!(
        "accepted — fleet '{fleet}' updated; previous version kept at {}",
        kept.display()
    );
    if super::loop_run::run_lock::is_held(mur_home, fleet) {
        println!(
            "a run of '{fleet}' is live and keeps the definition it started with; the next run uses this one"
        );
    }
    Ok(())
}

/// Keep `current_raw` under `history/`, then replace `fleet.yaml` with
/// `new_raw` by temp-file + rename. Returns where the old version went.
fn apply(mur_home: &Path, fleet: &str, current_raw: &str, new_raw: &str) -> Result<PathBuf> {
    let history = store::fleet_dir(mur_home, fleet).join(FLEET_HISTORY_DIR);
    std::fs::create_dir_all(&history).with_context(|| format!("create {}", history.display()))?;
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let kept = history.join(format!("fleet.{stamp}.yaml"));
    std::fs::write(&kept, current_raw).with_context(|| format!("write {}", kept.display()))?;
    prune_history(&history);

    let path = store::fleet_path(mur_home, fleet);
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, new_raw).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(kept)
}

/// Drop the oldest kept versions beyond [`FLEET_HISTORY_KEEP`]. Names sort by
/// time. Best-effort: a version that cannot be removed only costs disk.
fn prune_history(history: &Path) {
    let Ok(rd) = std::fs::read_dir(history) else {
        return;
    };
    let mut kept: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("fleet.") && n.ends_with(".yaml"))
        })
        .collect();
    kept.sort();
    let excess = kept.len().saturating_sub(FLEET_HISTORY_KEEP);
    for p in kept.into_iter().take(excess) {
        let _ = std::fs::remove_file(p);
    }
}

pub fn cmd_decline(mur_home: &Path, agent: &str, id: &str) -> Result<()> {
    let path = proposal_dir(mur_home, agent).join(format!("{id}.yaml"));
    if !path.is_file() {
        bail!("no fleet proposal {id:?} from agent '{agent}'");
    }
    std::fs::remove_file(&path).with_context(|| format!("remove proposal {id}"))?;
    println!("declined {id}; fleet.yaml untouched");
    Ok(())
}

#[cfg(test)]
#[path = "proposal_tests.rs"]
mod tests;
