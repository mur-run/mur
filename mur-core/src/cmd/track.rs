//! `mur track` — inspect and clean up turn tracks (`<project>/.worktrees/turn-*`).
//!
//! The runtime reclaims stale tracks on its own whenever it opens a new one
//! (`task_runner::track_reclaim`). `prune` is the same sweep on demand, for a
//! project no agent has touched since its tracks went stale. It goes through
//! the same `mur_track::turn::reclaim` rules, so a track whose owner process
//! is still alive is never a candidate.

use anyhow::{Context, Result};
use clap::Subcommand;
use mur_track::turn::reclaim::{
    OpaqueProcess, StaleReason, StaleTrack, Survey, Vouch, project_root, reclaim_ignoring,
    survey_ignoring,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `<mur_home>/artifacts/<this>/<project>/` holds the patches `prune` saves.
pub const PRUNE_ARTIFACT_DIR: &str = "track-prune";
const ARTIFACTS_DIR: &str = "artifacts";
const CONFIG_FILE: &str = "config.yaml";

#[derive(Debug, Subcommand)]
pub enum TrackAction {
    /// Reclaim stale turn tracks: released, owner process gone, or (no owner
    /// record) older than 24h. Each diff is saved as a patch first.
    Prune {
        /// Repository to sweep (any directory inside it). Default: current directory.
        #[arg(long)]
        project: Option<PathBuf>,
        /// List what would be reclaimed; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Grace period, e.g. `0`, `10m`, `2h`. Default: `turn_track.stale_grace_mins`.
        #[arg(long)]
        grace: Option<String>,
        /// Machine-readable output: one JSON array on stdout.
        #[arg(long)]
        json: bool,
        /// Vouch that these processes — ones a previous prune listed as
        /// refusing inspection, each as `<pid>:<token>` — are in none of the
        /// tracks. Only that very process is accepted (a pid reused since
        /// carries another token); every other process is still checked.
        #[arg(
            long = "ignore-opaque",
            value_name = "PID:TOKEN",
            num_args = 1..,
            value_delimiter = ','
        )]
        ignore_opaque: Vec<Vouch>,
    },
}

pub fn run(mur_home: &Path, action: TrackAction) -> Result<()> {
    match action {
        TrackAction::Prune {
            project,
            dry_run,
            grace,
            json,
            ignore_opaque,
        } => {
            let dir = match project {
                Some(p) => p,
                None => std::env::current_dir().context("current directory")?,
            };
            let grace_arg = grace;
            let grace = match &grace_arg {
                Some(g) => parse_grace(g)?,
                None => configured_grace(mur_home),
            };
            let opts = PruneOpts {
                dry_run,
                grace,
                grace_arg,
                json,
                ignore_opaque,
            };
            prune(mur_home, &dir, &opts, &mut std::io::stdout())
        }
    }
}

pub(crate) struct PruneOpts {
    pub dry_run: bool,
    pub grace: Duration,
    /// `--grace` as typed, repeated in the `--ignore-opaque` hint so the
    /// suggested rerun judges staleness the same way.
    pub grace_arg: Option<String>,
    pub json: bool,
    /// Opaque processes the user vouched for (`--ignore-opaque`).
    pub ignore_opaque: Vec<Vouch>,
}

fn parse_grace(s: &str) -> Result<Duration> {
    mur_common::limits::parse_duration(s).ok_or_else(|| {
        anyhow::anyhow!(
            "unrecognised duration `{s}` — use a number of seconds or a unit \
             suffix, e.g. `0`, `10m`, `2h`"
        )
    })
}

fn configured_grace(mur_home: &Path) -> Duration {
    let mins = mur_common::config::Config::load_or_default(&mur_home.join(CONFIG_FILE))
        .turn_track
        .stale_grace_mins;
    Duration::from_secs(mins.saturating_mul(60))
}

/// Hex digits of the path hash in a [`patch_dir`] name.
const PROJECT_ID_LEN: usize = 12;

/// Where patches for `project` go: one directory per repository, named
/// `<checkout>-<hash of its canonical path>` — readable, yet `/a/app` and
/// `/b/app` never share one. Within it, [`reclaim`] never overwrites an
/// earlier salvage of a reused track name.
pub(crate) fn patch_dir(mur_home: &Path, project: &Path) -> PathBuf {
    let name = project
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".into());
    let hash = blake3::hash(project.as_os_str().as_encoded_bytes()).to_hex();
    mur_home
        .join(ARTIFACTS_DIR)
        .join(PRUNE_ARTIFACT_DIR)
        .join(format!("{name}-{}", &hash[..PROJECT_ID_LEN]))
}

fn reason_label(r: StaleReason) -> &'static str {
    match r {
        StaleReason::Released => "released",
        StaleReason::OwnerDead => "owner_dead",
        StaleReason::Legacy => "legacy",
        StaleReason::Incomplete => "incomplete",
    }
}

#[derive(serde::Serialize)]
struct Row {
    name: String,
    path: PathBuf,
    reason: &'static str,
    /// `reclaimed`, `would_reclaim`, `failed`, or `blocked` (kept because
    /// the process scan was incomplete; see `blocked_by`).
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// For a `blocked` row: the processes that refused inspection and may
    /// be ours (we could not rule that out).
    #[serde(skip_serializing_if = "Option::is_none")]
    blocked_by: Option<Vec<OpaqueProcess>>,
    /// For a `blocked` row: the process list, or some process in it, could
    /// not be read. Reported next to `blocked_by`, never folded into it.
    #[serde(skip_serializing_if = "Option::is_none")]
    scan_failed: Option<bool>,
}

pub(crate) fn prune(
    mur_home: &Path,
    dir: &Path,
    opts: &PruneOpts,
    out: &mut dyn Write,
) -> Result<()> {
    let project = project_root(dir)?;
    let found = survey_ignoring(&project, opts.grace, &opts.ignore_opaque)?;
    let patches = patch_dir(mur_home, &project);
    let rows: Vec<Row> = found
        .stale
        .iter()
        .map(|t| one(&project, t, &patches, opts, &found))
        .collect();
    let blocked: Vec<Row> = found
        .blocked
        .iter()
        .map(|t| Row {
            status: "blocked",
            blocked_by: Some(found.opaque.clone()),
            scan_failed: Some(found.scan_failed),
            ..row_for(t)
        })
        .collect();

    if opts.json {
        let all: Vec<&Row> = rows.iter().chain(&blocked).collect();
        serde_json::to_writer_pretty(&mut *out, &all)?;
        writeln!(out)?;
    } else {
        if !(rows.is_empty() && !blocked.is_empty()) {
            print_table(out, &project, &rows, opts.dry_run)?;
        }
        print_blocked(out, &project, &blocked, &found, opts)?;
    }
    if rows.iter().any(|r| r.status == "failed") {
        anyhow::bail!("some turn tracks could not be reclaimed");
    }
    Ok(())
}

fn row_for(t: &StaleTrack) -> Row {
    Row {
        name: t.name.clone(),
        path: t.path.clone(),
        reason: reason_label(t.reason),
        status: "would_reclaim",
        patch: None,
        error: None,
        blocked_by: None,
        scan_failed: None,
    }
}

fn one(project: &Path, t: &StaleTrack, patches: &Path, opts: &PruneOpts, found: &Survey) -> Row {
    let mut row = row_for(t);
    if opts.dry_run {
        return row;
    }
    let want = patches.join(format!("{}.patch", t.name));
    match reclaim_ignoring(project, t, &want, &found.vouched) {
        Ok(patch) => {
            row.status = "reclaimed";
            // An empty diff is nothing to point the user at.
            if std::fs::metadata(&patch).map(|m| m.len()).unwrap_or(0) > 0 {
                row.patch = Some(patch);
            }
        }
        Err(e) => {
            row.status = "failed";
            row.error = Some(format!("{e:#}"));
        }
    }
    row
}

/// Tracks an incomplete process scan kept, and which processes blinded it:
/// without this, "No stale turn tracks" would read as nothing to do when
/// the truth is "could not check" (#2723).
fn print_blocked(
    out: &mut dyn Write,
    project: &Path,
    blocked: &[Row],
    found: &Survey,
    opts: &PruneOpts,
) -> Result<()> {
    let (opaque, scan_failed) = (&found.opaque, found.scan_failed);
    if blocked.is_empty() {
        return Ok(());
    }
    writeln!(
        out,
        "Kept {} stale turn track(s) in {}: the process scan was incomplete, \
         so any of them might be in use.",
        blocked.len(),
        project.display()
    )?;
    // Both causes can hold at once; naming a process must not hide a read
    // failure (review on #2725).
    if scan_failed {
        writeln!(
            out,
            "  The process list, or a process in it, could not be read."
        )?;
    }
    if !opaque.is_empty() {
        let who: Vec<String> = opaque
            .iter()
            .map(|p| {
                let mut who = p.pid.to_string();
                if let Some(n) = &p.name {
                    who.push_str(&format!(" {n}"));
                }
                match &p.token {
                    Some(t) => who.push_str(&format!(" (token {t})")),
                    None => who.push_str(" (no token: cannot be ignored)"),
                }
                who
            })
            .collect();
        writeln!(
            out,
            "  Processes that refused inspection and may belong to you: {}",
            who.join(", ")
        )?;
    }
    for r in blocked {
        writeln!(out, "  {:<12} {}", r.reason, r.name)?;
    }
    writeln!(
        out,
        "Once the process scan works again, run prune again to re-check; \
         tracks still in use stay protected."
    )?;
    // A read failure keeps everything whatever is vouched for, and so does
    // a process with no token, so the hint would only lead to a refusal.
    if !opaque.is_empty() && !scan_failed && opaque.iter().all(|p| p.token.is_some()) {
        writeln!(
            out,
            "If you are sure none of those processes works in these tracks: {}",
            ignore_hint(project, opaque, &found.vouched, opts)
        )?;
    }
    Ok(())
}

/// The rerun that vouches for `opaque` (and keeps what was already
/// vouched): the same project, `--dry-run` and `--grace` as this run, so
/// pasting it never sweeps another repository or turns a dry run into a
/// real one (review on #2727). Shell-quoted.
pub(crate) fn ignore_hint(
    project: &Path,
    opaque: &[OpaqueProcess],
    vouched: &[OpaqueProcess],
    opts: &PruneOpts,
) -> String {
    let vouches: Vec<String> = vouched
        .iter()
        .chain(opaque)
        .filter_map(OpaqueProcess::vouch)
        .fold(Vec::new(), |mut seen, v| {
            if !seen.contains(&v) {
                seen.push(v);
            }
            seen
        })
        .iter()
        .map(Vouch::to_string)
        .collect();
    let mut cmd = vec![
        "mur track prune".to_owned(),
        format!(
            "--project {}",
            shell_words::quote(&project.to_string_lossy())
        ),
    ];
    if opts.dry_run {
        cmd.push("--dry-run".into());
    }
    if let Some(g) = &opts.grace_arg {
        cmd.push(format!("--grace {}", shell_words::quote(g)));
    }
    cmd.push(format!("--ignore-opaque {}", vouches.join(",")));
    cmd.join(" ")
}

fn print_table(out: &mut dyn Write, project: &Path, rows: &[Row], dry_run: bool) -> Result<()> {
    if rows.is_empty() {
        writeln!(out, "No stale turn tracks in {}.", project.display())?;
        return Ok(());
    }
    let verb = if dry_run {
        "Would reclaim"
    } else {
        "Reclaimed"
    };
    let done = rows.iter().filter(|r| r.status != "failed").count();
    writeln!(out, "{verb} {done} turn track(s) in {}:", project.display())?;
    for r in rows {
        write!(out, "  {:<12} {}", r.reason, r.name)?;
        match (&r.patch, &r.error) {
            (_, Some(e)) => writeln!(out, "  FAILED: {e}")?,
            (Some(p), _) => writeln!(out, "  → git apply --3way {}", p.display())?,
            _ => writeln!(out)?,
        }
    }
    if dry_run {
        writeln!(out, "Run again without --dry-run to reclaim them.")?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "track_tests.rs"]
mod tests;
