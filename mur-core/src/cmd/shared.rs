//! `mur shared` — the Agent Shared Area (`<mur_home>/shared/<agent>/<run>/`).
//!
//! `prune` and the daemon's periodic sweep are one function, [`sweep`]: a
//! `<run>` directory is deleted when the newest mtime anywhere in its tree is
//! older than the retention window, so a run an agent is still writing keeps
//! extending its own life (the same grace idea as `mur track prune`).
//!
//! What a sweep never touches:
//! - the `shared/` root or a `shared/<agent>/` directory — only the `<run>`
//!   directories inside it, each removed whole, never trimmed;
//! - anything that is not a real directory at the run level (loose files,
//!   symlinks), and any symlink inside a run: the tree is walked with
//!   `symlink_metadata` and never followed, so a link cannot make the sweep
//!   read or delete outside `shared/`;
//! - a run whose age cannot be established (unreadable entry, mtime in the
//!   future): unknown is kept.

use anyhow::{Context, Result};
use clap::Subcommand;
use mur_common::agent_name::{NameMatch, match_agent_name, validate_agent_name};
use serde::Serialize;
use std::fs::Metadata;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const CONFIG_FILE: &str = "config.yaml";

#[derive(Debug, Subcommand)]
pub enum SharedAction {
    /// Delete run directories under `~/.mur/shared/` whose newest file is
    /// older than the retention window. Whole runs only; an agent's own
    /// `shared/<agent>/` directory is never removed.
    Prune {
        /// Retention window, e.g. `12h`, `7d`. Default: `shared.retention`.
        #[arg(long)]
        older_than: Option<String>,
        /// List what would be deleted; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Only this agent's runs. Default: every agent.
        #[arg(long)]
        agent: Option<String>,
        /// Machine-readable output: one JSON array on stdout.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(mur_home: &Path, action: SharedAction) -> Result<()> {
    match action {
        SharedAction::Prune {
            older_than,
            dry_run,
            agent,
            json,
        } => {
            let retention = match older_than {
                Some(s) => parse_older_than(&s)?,
                None => configured(mur_home).retention(),
            };
            let agent = agent.map(|a| resolve_agent(mur_home, &a)).transpose()?;
            let rows = sweep(mur_home, retention, dry_run, agent.as_deref());
            let mut out = std::io::stdout();
            if json {
                serde_json::to_writer_pretty(&mut out, &rows)?;
                writeln!(out)?;
            } else {
                print_table(&mut out, &rows, retention, dry_run)?;
            }
            if rows.iter().any(|r| r.status == Status::Failed) {
                anyhow::bail!("some shared runs could not be deleted");
            }
            Ok(())
        }
    }
}

/// `shared:` from `<mur_home>/config.yaml`, defaults when absent.
pub fn configured(mur_home: &Path) -> mur_common::config::SharedConfig {
    mur_common::config::Config::load_or_default(&mur_home.join(CONFIG_FILE)).shared
}

fn parse_older_than(s: &str) -> Result<Duration> {
    mur_common::limits::parse_duration(s).ok_or_else(|| {
        anyhow::anyhow!(
            "unrecognised duration `{s}` — use a number of seconds or a unit \
             suffix, e.g. `12h`, `7d`"
        )
    })
}

/// A typed `--agent` resolved against the directories under `shared/`, by the
/// shared selection rule (case-insensitive, exact spelling wins).
fn resolve_agent(mur_home: &Path, typed: &str) -> Result<String> {
    validate_agent_name(typed).map_err(|e| anyhow::anyhow!("invalid agent name `{typed}`: {e}"))?;
    let names: Vec<String> = subdirs(&mur_common::paths::shared_dir(mur_home))
        .into_iter()
        .filter_map(|p| p.file_name()?.to_str().map(str::to_string))
        .collect();
    match match_agent_name(&names, typed) {
        NameMatch::Found(n) => Ok(n),
        NameMatch::Missing => anyhow::bail!("no shared directory for agent `{typed}`"),
        NameMatch::Ambiguous(v) => {
            anyhow::bail!("`{typed}` is ambiguous in shared/: {}", v.join(", "))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Deleted,
    WouldDelete,
    Failed,
}

/// One run directory the sweep judged stale.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub agent: String,
    pub run: String,
    pub path: PathBuf,
    /// Seconds since the newest mtime in the run's tree.
    pub idle_secs: u64,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Delete (or, with `dry_run`, list) every stale run directory, optionally
/// limited to one agent. Returns only the runs judged stale, never the kept
/// ones. Never panics and never aborts early: a run that fails to delete is a
/// `Failed` row and the sweep moves on.
pub fn sweep(mur_home: &Path, retention: Duration, dry_run: bool, agent: Option<&str>) -> Vec<Row> {
    sweep_at(mur_home, retention, dry_run, agent, SystemTime::now())
}

pub(crate) fn sweep_at(
    mur_home: &Path,
    retention: Duration,
    dry_run: bool,
    agent: Option<&str>,
    now: SystemTime,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for agent_dir in subdirs(&mur_common::paths::shared_dir(mur_home)) {
        let Some(agent_name) = agent_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // The name becomes a path segment of a deletion: only valid agent
        // names are swept, and a `--agent` filter is an exact match.
        if validate_agent_name(agent_name).is_err() || agent.is_some_and(|a| a != agent_name) {
            continue;
        }
        for run_dir in subdirs(&agent_dir) {
            let Some(run) = run_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(newest) = newest_mtime(&run_dir) else {
                continue;
            };
            // `Err` = mtime in the future (clock skew): age unknown, keep.
            let Ok(idle) = now.duration_since(newest) else {
                continue;
            };
            if idle <= retention {
                continue;
            }
            let (status, error) = if dry_run {
                (Status::WouldDelete, None)
            } else {
                match std::fs::remove_dir_all(&run_dir) {
                    Ok(()) => (Status::Deleted, None),
                    Err(e) => (Status::Failed, Some(e.to_string())),
                }
            };
            rows.push(Row {
                agent: agent_name.to_string(),
                run: run.to_string(),
                path: run_dir.clone(),
                idle_secs: idle.as_secs(),
                status,
                error,
            });
        }
    }
    rows
}

/// Real (non-symlink) directories directly inside `dir`, sorted. A symlink is
/// skipped even when it points at a directory: following it would let a link
/// planted in `shared/<agent>/` aim a deletion anywhere.
fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

/// The newest mtime of `dir` and everything under it, links not followed
/// (a symlink counts by its own mtime). `None` when any entry cannot be
/// read: a partial answer could mark a live run stale.
fn newest_mtime(dir: &Path) -> Option<SystemTime> {
    let mut newest = mtime(&std::fs::symlink_metadata(dir).ok()?)?;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).ok()? {
            let entry = entry.ok()?;
            let meta = std::fs::symlink_metadata(entry.path()).ok()?;
            newest = newest.max(mtime(&meta)?);
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Some(newest)
}

fn mtime(m: &Metadata) -> Option<SystemTime> {
    m.modified().ok()
}

fn print_table(
    out: &mut dyn Write,
    rows: &[Row],
    retention: Duration,
    dry_run: bool,
) -> Result<()> {
    if rows.is_empty() {
        writeln!(
            out,
            "No shared runs idle for more than {}s.",
            retention.as_secs()
        )?;
        return Ok(());
    }
    let verb = if dry_run { "Would delete" } else { "Deleted" };
    for r in rows {
        let label = match r.status {
            Status::Deleted => verb.to_string(),
            Status::WouldDelete => "Would delete".to_string(),
            Status::Failed => format!("FAILED ({})", r.error.as_deref().unwrap_or("unknown")),
        };
        writeln!(
            out,
            "{label}: {}/{} (idle {}s)",
            r.agent, r.run, r.idle_secs
        )
        .context("write")?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "shared_tests.rs"]
mod tests;
