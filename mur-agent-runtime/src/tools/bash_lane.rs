//! Build-lane routing for every `bash` spawn (sealed build-lane routing
//! phase 1, #2783).
//!
//! Cargo must build where the sandbox lets build scripts execute. Exec
//! permission is fixed at seal, so a worktree created afterwards has a
//! `target/` the kernel refuses; [`mur_track::turn::lane::resolve_build_lane`]
//! picks a lane that was executable at seal time, judged against the policy
//! the seal actually installed ([`crate::sandbox::sealed_exec`]).

use crate::tools::bash_track::{command_segments, command_triggers, is_assignment};
use crate::tools::fs_policy::SessionCwd;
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

/// Inside a track: the track's project. Otherwise: the git worktree holding
/// `cwd`. `None` when no Cargo workspace is there.
fn build_site(session_cwd: &SessionCwd, cwd: &Path) -> Option<BuildSite> {
    let in_track =
        crate::tools::bash_jobs::current_task_id().and_then(|id| session_cwd.track_of(&id));
    if let Some((project, track)) = in_track {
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

/// For this spawn: the `CARGO_TARGET_DIR` pair, plus a note for the model
/// (a warm clone, or why there is no lane). `may_exec` answers for the seal.
pub(crate) async fn prepare(
    session_cwd: &SessionCwd,
    agent: Option<&(PathBuf, String)>,
    cwd: &Path,
    command: &str,
    may_exec: fn(&Path) -> bool,
) -> (Option<(String, String)>, Option<String>) {
    if sets_target_dir(command) {
        return (None, None);
    }
    let Some(site) = build_site(session_cwd, cwd) else {
        return (None, None);
    };
    let cfg = agent
        .map(|(home, _)| {
            Config::load_or_default(&home.join("config.yaml"))
                .turn_track
                .warm_build_cache
        })
        .unwrap_or_default();
    let decision = resolve_build_lane(
        &LaneRequest {
            checkout: &site.checkout,
            rel: &site.rel,
            subdir: cfg.validated_subdir(),
            track_name: site.track_name.as_deref(),
        },
        &may_exec,
    );
    let triggered = command_triggers(command, &cfg.triggers);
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
