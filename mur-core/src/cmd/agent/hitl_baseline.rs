//! `mur agent hitl <agent> shadow-report baseline [--disposable a,b] [--json]` —
//! the two PR-1 outputs (spec §10.3 and §6): how a path-only rule compares
//! with the shadow model over the same eligible calls, and how big those
//! calls were. Reads files only, like `releases --shadow`.
//!
//! It does not pick the §10.3 outcome row: that needs the after-the-fact
//! review of the rows the two disagree on, and the report says so.

use std::path::Path;

use anyhow::Result;
use mur_common::hitl::reviewer::baseline::{
    BaselineCounts, DISPOSABLE_PATH_DEFAULTS, SIZE_PERCENTILES, nearest_rank, rule_releases, tally,
};
use mur_common::hitl::reviewer::honoured;
use serde::Serialize;

use super::hitl_releases::{ReleaseRow, read_log, shadow_rows, size};
use super::resolve_mur_home;
use crate::a2a_dial::canonicalize_agent_name;

const SPEC_BASELINE: &str = "spec §10.3";
const SPEC_SIZES: &str = "spec §6 cap input";
const REVIEW_HINT: &str = "Rows needing after-the-fact review (§10.2): model-only and rule-only \
                           rows — run `mur agent hitl {agent} releases --shadow`.";
const NO_SIZES: &str = "no eligible call was under the sizing ceiling";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SizeStats {
    /// Rows with a measured size (`eligible_bytes: Some`).
    pub measured: usize,
    /// `(percentile, bytes)`, nearest-rank over the measured rows.
    pub percentiles: Vec<(u8, u64)>,
    pub max: Option<u64>,
    /// Rows past the sizing ceiling (`eligible_bytes: None`).
    pub over_ceiling: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BaselineReport {
    pub agent: String,
    pub disposable: Vec<String>,
    pub counts: BaselineCounts,
    pub sizes: SizeStats,
}

/// The model side counts an *honoured* allow (§5.2), not the raw decision.
pub fn build(agent: &str, rows: &[ReleaseRow], disposable: &[&str]) -> BaselineReport {
    let tuples: Vec<(bool, bool, Option<bool>)> = rows
        .iter()
        .map(|r| {
            let model = honoured(
                r.verdict.decision,
                r.matches_user_request,
                r.verdict.blast_radius,
            );
            (model, rule_releases(&r.paths, disposable), r.human)
        })
        .collect();
    let mut measured: Vec<u64> = rows.iter().filter_map(|r| r.eligible_bytes).collect();
    measured.sort_unstable();
    let sizes = SizeStats {
        measured: measured.len(),
        percentiles: SIZE_PERCENTILES
            .iter()
            .filter_map(|&p| nearest_rank(&measured, p).map(|b| (p, b)))
            .collect(),
        max: measured.last().copied(),
        over_ceiling: rows.iter().filter(|r| r.eligible_bytes.is_none()).count(),
    };
    BaselineReport {
        agent: agent.into(),
        disposable: disposable.iter().map(|s| s.to_string()).collect(),
        counts: tally(&tuples),
        sizes,
    }
}

pub fn render(r: &BaselineReport) -> String {
    let c = &r.counts;
    let mut out = format!(
        "Static baseline for {} over {} eligible shadow calls ({SPEC_BASELINE})\n\
         | Measure | Model | Rule |\n\
         |---|---|---|\n\
         | Would release | {} | {} |\n\
         | ... of which the human denied at the prompt | {} | {} |\n\
         Released by both: {} · model only: {} · rule only: {}\n{}\n\n",
        r.agent,
        c.eligible,
        c.model_allow,
        c.rule_allow,
        c.model_allow_human_deny,
        c.rule_allow_human_deny,
        c.both,
        c.model_only,
        c.rule_only,
        REVIEW_HINT.replace("{agent}", &r.agent),
    );
    let s = &r.sizes;
    out += &format!("Eligible-call sizes ({SPEC_SIZES}), {} calls\n", c.eligible);
    match s.max {
        None => out += &format!("{NO_SIZES} · over sizing ceiling: {}\n", s.over_ceiling),
        Some(max) => {
            let pcts: Vec<String> = s
                .percentiles
                .iter()
                .map(|(p, b)| format!("p{p} {}", size(Some(*b))))
                .collect();
            out += &format!(
                "{} · max {} · over sizing ceiling: {}\n",
                pcts.join(" · "),
                size(Some(max)),
                s.over_ceiling
            );
        }
    }
    out
}

pub fn cmd_hitl_baseline(agent: &str, disposable: Option<&[String]>, json: bool) -> Result<()> {
    let home = resolve_mur_home()?;
    let name = canonicalize_agent_name(&home, agent);
    print!("{}", report(&home, &name, disposable, json)?);
    Ok(())
}

fn report(
    mur_home: &Path,
    agent: &str,
    disposable: Option<&[String]>,
    json: bool,
) -> Result<String> {
    let rows = match read_log(mur_home, agent)? {
        Some(l) => shadow_rows(&l.channel_id, &l.events, &l.pubkey),
        None => Vec::new(),
    };
    // `--disposable` replaces the defaults for this run (open question 3
    // defers a per-project list).
    let list: Vec<&str> = match disposable {
        Some(d) => d
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect(),
        None => DISPOSABLE_PATH_DEFAULTS.to_vec(),
    };
    let r = build(agent, &rows, &list);
    Ok(if json {
        serde_json::to_string_pretty(&r)? + "\n"
    } else {
        render(&r)
    })
}

#[cfg(test)]
#[path = "hitl_baseline_tests.rs"]
mod tests;
