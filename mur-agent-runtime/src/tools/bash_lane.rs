//! Build-lane routing for every `bash` spawn (sealed build-lane routing
//! phase 1, #2783).
//!
//! Cargo must build where the sandbox lets build scripts execute. Exec
//! permission is fixed at seal, so a worktree created afterwards has a
//! `target/` the kernel refuses; [`mur_track::turn::lane::resolve_build_lane`]
//! picks a lane that was executable at seal time, judged against the policy
//! the seal actually installed ([`crate::sandbox::sealed_exec`]).

use crate::tools::bash_track::{command_segments, command_triggers, is_assignment};
use crate::tools::fs_policy::{SessionCwd, in_sibling_checkout};
use mur_common::config::{Config, WarmBuildCacheConfig};
use mur_track::turn::lane::{BuildLane, Lane, LaneRequest, resolve_build_lane, workspace_rel};
use mur_track::turn::lane_owner::{LaneOwner, write_owner};
use mur_track::turn::warm::{SkipReason, WarmOutcome, warm_build_cache};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The variable Cargo reads for its target dir.
pub const CARGO_TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";
/// Cargo's flag for the same.
const TARGET_DIR_FLAG: &str = "--target-dir";
/// Marks a project as a Cargo project.
const CARGO_MANIFEST: &str = "Cargo.toml";

/// Lanes routed for each turn track, so destroying the track removes the lane
/// its builds actually used (which may sit in another checkout under rule 2).
fn routed() -> &'static Mutex<HashMap<PathBuf, Vec<PathBuf>>> {
    static ROUTED: OnceLock<Mutex<HashMap<PathBuf, Vec<PathBuf>>>> = OnceLock::new();
    ROUTED.get_or_init(Default::default)
}

fn remember(track: &Path, dir: &Path) {
    let mut map = routed().lock().unwrap_or_else(|e| e.into_inner());
    let dirs = map.entry(track.to_path_buf()).or_default();
    if !dirs.iter().any(|d| d == dir) {
        dirs.push(dir.to_path_buf());
    }
}

/// Every lane dir routed for `track` in this process, forgotten on read.
pub(crate) fn take_routed(track: &Path) -> Vec<PathBuf> {
    routed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(track)
        .unwrap_or_default()
}

/// True when `cmd` already picks Cargo's target dir. Routing then stays out
/// of the way (spec §3.2): the operator's choice wins.
pub fn sets_target_dir(cmd: &str) -> bool {
    command_segments(cmd).iter().any(|seg| {
        seg.split_whitespace().any(|w| {
            w == TARGET_DIR_FLAG
                || w.starts_with(&format!("{TARGET_DIR_FLAG}="))
                || (is_assignment(w) && w.starts_with(&format!("{CARGO_TARGET_DIR_ENV}=")))
                || w == format!("export {CARGO_TARGET_DIR_ENV}")
        })
    }) || cmd.contains(&format!("export {CARGO_TARGET_DIR_ENV}="))
}

/// Where the build runs from: the checkout, the workspace inside it, the
/// tree whose sources a warm clone must freshen, and the track's name.
struct BuildSite {
    checkout: PathBuf,
    rel: PathBuf,
    sources: PathBuf,
    track_name: Option<String>,
}

/// Inside a track: the track's project. Otherwise, and for a `cwd` in a sibling
/// worktree of the track: the git worktree holding `cwd`. `None` when no Cargo
/// workspace is there.
///
/// A sibling must not share the track's lane: a warm clone freshens only the
/// track's sources, so Cargo could take the sibling's edits for already built.
fn build_site(session_cwd: &SessionCwd, cwd: &Path) -> Option<BuildSite> {
    let in_track =
        crate::tools::bash_jobs::current_task_id().and_then(|id| session_cwd.track_of(&id));
    if let Some((project, track)) = in_track
        && !in_sibling_checkout(&project, &track, cwd)
    {
        let rel = workspace_rel(&track, cwd)
            .or_else(|| project.join(CARGO_MANIFEST).is_file().then(PathBuf::new))?;
        let name = track.file_name()?.to_str()?.to_string();
        return Some(BuildSite {
            checkout: project,
            rel,
            sources: track,
            track_name: Some(name),
        });
    }
    let checkout = mur_common::repo_walk::git_root_of(cwd)?;
    let rel = workspace_rel(&checkout, cwd)?;
    Some(BuildSite {
        sources: checkout.clone(),
        checkout,
        rel,
        track_name: None,
    })
}

/// The routing decision for `cwd`, with no side effects: the build site, the
/// warm-cache config and what [`resolve_build_lane`] picked. `None` when no
/// Cargo workspace holds `cwd`.
fn decide(
    session_cwd: &SessionCwd,
    agent: Option<&(PathBuf, String)>,
    cwd: &Path,
    may_exec: fn(&Path) -> bool,
) -> Option<(BuildSite, WarmBuildCacheConfig, BuildLane)> {
    let site = build_site(session_cwd, cwd)?;
    let cfg = agent
        .map(|(home, _)| {
            Config::load_or_default(&home.join("config.yaml"))
                .turn_track
                .warm_build_cache
        })
        .unwrap_or_default();
    let lane = resolve_build_lane(
        &LaneRequest {
            checkout: &site.checkout,
            rel: &site.rel,
            subdir: cfg.validated_subdir(),
            track_name: site.track_name.as_deref(),
        },
        &may_exec,
    );
    Some((site, cfg, lane))
}

/// Where routing would build `cwd`, for a message after a build already
/// failed. Read-only: no owner marker, no warm clone.
pub(crate) fn lane_for(
    session_cwd: &SessionCwd,
    agent: Option<&(PathBuf, String)>,
    cwd: &Path,
    may_exec: fn(&Path) -> bool,
) -> Option<BuildLane> {
    decide(session_cwd, agent, cwd, may_exec).map(|(_, _, lane)| lane)
}

/// The target dir `cmd` picks for itself, resolved against `cwd`: the last of
/// `--target-dir X`, `--target-dir=X` or `CARGO_TARGET_DIR=X`. `None` when the
/// value is not a literal path (a variable, `~`, a substitution), because
/// nothing here expands the shell.
pub fn explicit_target_dir(cmd: &str, cwd: &Path) -> Option<PathBuf> {
    let env_prefix = format!("{CARGO_TARGET_DIR_ENV}=");
    let flag_prefix = format!("{TARGET_DIR_FLAG}=");
    let mut found = None;
    for seg in command_segments(cmd) {
        let mut words = seg.split_whitespace().peekable();
        while let Some(w) = words.next() {
            let value = if w == TARGET_DIR_FLAG {
                words.peek().copied()
            } else if let Some(v) = w.strip_prefix(&flag_prefix) {
                Some(v)
            } else {
                w.strip_prefix("export ")
                    .unwrap_or(w)
                    .strip_prefix(&env_prefix)
            };
            if let Some(v) = value.map(|v| v.trim_matches(['"', '\'']))
                && !v.is_empty()
                && !v.contains(['$', '`', '~', '*'])
            {
                found = Some(v.to_string());
            }
        }
    }
    found.map(|v| {
        let p = PathBuf::from(v);
        if p.is_absolute() { p } else { cwd.join(p) }
    })
}

/// A build command picked its own target dir and the seal will refuse to run
/// build scripts from it. The command still runs (spec §3.6 row 1): the
/// operator's choice is theirs, but they hear why it may fail.
fn explicit_dir_warning(dir: &Path, lane: Option<&BuildLane>) -> String {
    let alt = match lane {
        Some(BuildLane::Routed { lane, .. }) => {
            format!("routing would build in {}", lane.dir().display())
        }
        Some(BuildLane::Default) => "the checkout's own target dir is executable".to_string(),
        Some(BuildLane::NoLane { grant }) => format!(
            "there is no build lane here; add {} to processes.spawn.allowed_dirs and \
             restart the agent",
            grant.display()
        ),
        None => "no build lane applies here".to_string(),
    };
    format!(
        "[build lane: {} is not executable under this agent's sandbox, so build scripts \
         may fail with \"Operation not permitted\"; {alt}.]",
        dir.display()
    )
}

/// For this spawn: the `CARGO_TARGET_DIR` pair, plus a note for the model
/// (a warm clone, why there is no lane, or that an explicit target dir will
/// not run). `may_exec` answers for the seal.
pub(crate) async fn prepare(
    session_cwd: &SessionCwd,
    agent: Option<&(PathBuf, String)>,
    cwd: &Path,
    command: &str,
    may_exec: fn(&Path) -> bool,
) -> (Option<(String, String)>, Option<String>) {
    let explicit = sets_target_dir(command);
    let Some((site, cfg, decision)) = decide(session_cwd, agent, cwd, may_exec) else {
        return (None, None);
    };
    let triggered = command_triggers(command, &cfg.triggers);
    if explicit {
        // Never rerouted, but a build that will hit the seal is told so first.
        let warn = triggered
            .then(|| explicit_target_dir(command, cwd))
            .flatten()
            .filter(|dir| !may_exec(dir))
            .map(|dir| explicit_dir_warning(&dir, Some(&decision)));
        return (None, warn);
    }
    let lane = match decision {
        BuildLane::Routed { lane, .. } => lane,
        BuildLane::Default => return (None, None),
        no_lane @ BuildLane::NoLane { .. } => {
            return (None, triggered.then(|| no_lane.explain()).flatten());
        }
    };
    claim(&lane, &site);
    let pair = (
        CARGO_TARGET_DIR_ENV.to_string(),
        lane.dir().display().to_string(),
    );
    let note = if triggered {
        maybe_warm(lane, site.sources, cfg).await
    } else {
        None
    };
    (Some(pair), note)
}

/// Mark the lane as this process's before anything builds into it, so no
/// sweep in any checkout takes it mid-build. A failure is logged: the
/// markerless grace period still protects a fresh lane.
fn claim(lane: &Lane, site: &BuildSite) {
    let owner = LaneOwner {
        path: site.sources.clone(),
        pid: std::process::id(),
    };
    if let Err(e) = write_owner(&lane.root(), &lane.name, &owner) {
        tracing::warn!(lane = %lane.dir().display(), error = %e, "build lane owner marker not written");
    }
    if site.track_name.is_some() {
        remember(&site.sources, &lane.dir());
    }
}

/// Warm the lane on a background thread; a one-line note for the model when
/// it cloned or had to skip for a reason worth knowing.
async fn maybe_warm(lane: Lane, sources: PathBuf, cfg: WarmBuildCacheConfig) -> Option<String> {
    let out = tokio::task::spawn_blocking(move || warm_build_cache(&lane, &sources, &cfg))
        .await
        .unwrap_or_else(|e| WarmOutcome::Skipped(SkipReason::Failed(e.to_string())));
    match out {
        WarmOutcome::Warmed { elapsed } => Some(format!(
            "[warm build cache: cloned in {:.1}s]",
            elapsed.as_secs_f64()
        )),
        WarmOutcome::Skipped(SkipReason::LowDisk {
            free_gib,
            floor_gib,
        }) => Some(format!(
            "[warm build cache skipped: {free_gib} GiB free < {floor_gib} GiB floor; building cold]"
        )),
        WarmOutcome::Skipped(SkipReason::Failed(e)) => {
            Some(format!("[warm build cache skipped: {e}; building cold]"))
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "bash_lane_tests.rs"]
mod tests;
