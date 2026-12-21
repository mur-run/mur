//! `mur fleet run <fleet> --rerun <step>[,<step>…] [--downstream] [--run-id <id>]`
//! (#2954): run named steps of a finished run again, under that run's id.
//!
//! Every other step is skipped by the resume cursor and hands on the output
//! it recorded, so a rerun step sees exactly the inputs a fresh run would
//! have given it. The rerun steps run under a new rerun generation: the
//! original events stay as they were and the channel records the new attempt.

use std::collections::{BTreeSet, HashSet};

use super::*;

/// What the operator asked to run again.
#[derive(Debug, Clone, Default)]
pub struct RerunRequest {
    pub steps: Vec<String>,
    /// Also run again every step that depends on a named one, transitively.
    pub downstream: bool,
}

/// A rerun resolved against the fleet and its recorded run.
#[derive(Debug)]
pub(super) struct RerunPlan {
    pub(super) run_id: String,
    /// The goal the run was dispatched with, so every step's sub-goal — and
    /// the result keys the resume cursor matches — come out as they did.
    pub(super) goal: String,
    pub(super) steps: HashSet<String>,
}

pub(super) fn resolve(
    mur_home: &Path,
    fleet: &mur_common::fleet::Fleet,
    run_id: Option<&str>,
    req: &RerunRequest,
) -> Result<RerunPlan> {
    let name = &fleet.name;
    if fleet.procedure.is_empty() {
        bail!(
            "fleet '{name}' has no `procedure:` — --rerun needs fixed step ids, and a router \
             plan names its steps afresh on every run"
        );
    }
    let steps = expand(fleet, req)?;
    let run_id = match run_id {
        Some(id) => id.to_string(),
        None => latest_run(mur_home, name)?,
    };
    let Some(run) = crate::run_status::store::load_in_fleet(mur_home, name, &run_id)? else {
        bail!("fleet '{name}' has no recorded run `{run_id}` (see `mur fleet status {name}`)");
    };
    if !run.state.is_terminal() {
        bail!(
            "run `{run_id}` of fleet '{name}' is {:?}, not finished — --rerun only re-runs \
             steps of a run that has ended",
            run.state
        );
    }
    let job = super::super::jobs::list_jobs_raw(mur_home, name)?
        .into_iter()
        .find(|j| j.run_id.as_deref() == Some(run_id.as_str()));
    let goal = match job {
        Some(j) => j.text,
        None => {
            eprintln!("  warning: {}", standing_goal_warning(name, &run_id));
            fleet.goal.clone()
        }
    };
    Ok(RerunPlan {
        run_id,
        goal,
        steps,
    })
}

/// Said when a rerun's run has no job record, so it replays the fleet's
/// standing goal *as it is now*. That is the goal the run had if it ran on
/// the standing goal and nobody edited it since; if either is false, each
/// step's sub-goal differs from the original run's, and the operator should
/// know before trusting the comparison.
pub(super) fn standing_goal_warning(fleet: &str, run_id: &str) -> String {
    format!(
        "run `{run_id}` has no job record, so --rerun uses fleet '{fleet}'s current \
         standing goal; if that goal changed since the run, the rerun steps get \
         different sub-goals than the original run did"
    )
}

/// The named steps, checked against the procedure, plus — with
/// `--downstream` — every step that depends on one of them.
fn expand(fleet: &mur_common::fleet::Fleet, req: &RerunRequest) -> Result<HashSet<String>> {
    let known: BTreeSet<&str> = fleet.procedure.iter().map(|s| s.id.as_str()).collect();
    let mut picked: HashSet<String> = HashSet::new();
    for id in req.steps.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !known.contains(id) {
            let all: Vec<&str> = known.iter().copied().collect();
            bail!(
                "fleet '{}' has no step `{id}`; its steps are: {}",
                fleet.name,
                all.join(", ")
            );
        }
        picked.insert(id.to_string());
    }
    if picked.is_empty() {
        bail!("--rerun names no step");
    }
    if req.downstream {
        loop {
            let before = picked.len();
            for st in &fleet.procedure {
                if st.depends_on.iter().any(|d| picked.contains(d)) {
                    picked.insert(st.id.clone());
                }
            }
            if picked.len() == before {
                break;
            }
        }
    }
    Ok(picked)
}

/// The fleet's most recently started recorded run.
fn latest_run(mur_home: &Path, name: &str) -> Result<String> {
    crate::run_status::store::list_fleet_ids(mur_home, name)?
        .into_iter()
        .filter_map(|id| {
            let run = crate::run_status::store::load_in_fleet(mur_home, name, &id).ok()??;
            Some((run.started_at, id))
        })
        .max()
        .map(|(_, id)| id)
        .ok_or_else(|| anyhow::anyhow!("fleet '{name}' has no recorded run to --rerun"))
}

#[cfg(test)]
#[path = "rerun_tests.rs"]
mod tests;
