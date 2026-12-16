//! Build lanes: where Cargo output goes so build scripts can run under the
//! agent's seal (sealed build-lane routing, phase 1, #2783).
//!
//! Exec permission is fixed when the sandbox seals. A linked worktree created
//! after the seal has a `target/` the kernel will not let build scripts run
//! from, so its output is routed to a directory that was executable at seal
//! time. [`resolve_build_lane`] picks it. It never widens what the seal
//! grants: every lane it returns is one the caller's predicate approved.
//!
//! The predicate is the caller's, not a `SandboxPolicy`, because this crate
//! sits below the runtime that owns the policy. It must answer from the
//! policy captured at seal time — a policy rebuilt later lists worktrees the
//! kernel never covered.

use super::target::PROJECT_TARGET_DIR;
use std::path::{Path, PathBuf};

/// Marks a directory as a Cargo package or workspace root.
const CARGO_MANIFEST: &str = "Cargo.toml";

/// One routed output dir: `<checkout>/<rel>/target/<subdir>/<name>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    /// The checkout whose `target/` holds the lane.
    pub checkout: PathBuf,
    /// The Cargo workspace root, relative to its checkout.
    pub rel: PathBuf,
    /// `turn_track.warm_build_cache.turn_target_subdir`.
    pub subdir: String,
    /// The turn track's name, or the worktree's git admin id.
    pub name: String,
}

impl Lane {
    /// `<checkout>/<rel>/target`: the warm-clone source.
    pub fn target(&self) -> PathBuf {
        self.checkout.join(&self.rel).join(PROJECT_TARGET_DIR)
    }

    /// `<checkout>/<rel>/target/<subdir>`: where every lane of this target lives.
    pub fn root(&self) -> PathBuf {
        self.target().join(&self.subdir)
    }

    /// The dir Cargo builds into.
    pub fn dir(&self) -> PathBuf {
        self.root().join(&self.name)
    }
}

/// Which rule chose a [`BuildLane::Routed`] lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneRule {
    /// Rule 1 inside a turn track: the track's project target.
    Own,
    /// Rule 2: the main checkout's target.
    MainCheckout,
}

/// What [`resolve_build_lane`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildLane {
    /// Rule 1 outside a turn track: the default target is executable, so
    /// nothing is exported.
    Default,
    /// Build into `lane`.
    Routed { lane: Lane, rule: LaneRule },
    /// Rule 4: no executable lane. `grant` is the target dir a
    /// `processes.spawn.allowed_dirs` entry would fix it with.
    NoLane { grant: PathBuf },
}

impl BuildLane {
    /// One line for the model when there is no lane, else `None`.
    pub fn explain(&self) -> Option<String> {
        let BuildLane::NoLane { grant } = self else {
            return None;
        };
        Some(format!(
            "[build lane: none. Build scripts cannot run here: this checkout's target \
             was not executable when the agent's sandbox sealed, and no main-checkout \
             target was either. Add {} to processes.spawn.allowed_dirs and restart the \
             agent.]",
            grant.display()
        ))
    }
}

/// Input to [`resolve_build_lane`].
#[derive(Debug, Clone, Copy)]
pub struct LaneRequest<'a> {
    /// The checkout the build runs from: a turn track's project, or the
    /// worktree root holding the cwd.
    pub checkout: &'a Path,
    /// The Cargo workspace root relative to `checkout` (see [`workspace_rel`]).
    pub rel: &'a Path,
    /// `turn_track.warm_build_cache.turn_target_subdir`, validated.
    pub subdir: &'a str,
    /// The turn track's name when the build runs inside one.
    pub track_name: Option<&'a str>,
}

/// Pick the build lane. First match wins:
///
/// 1. the checkout's own target is executable — outside a track, leave it
///    alone; inside one, use `<project>/<rel>/target/<subdir>/<track>`;
/// 2. the checkout is a linked worktree whose main checkout's matching target
///    is executable — `<main>/<rel>/target/<subdir>/<name>`;
/// 3. (phase 3: the agent's fallback build root);
/// 4. none — do not redirect; [`BuildLane::explain`] says why.
///
/// `may_exec` must answer for the policy captured at seal time.
pub fn resolve_build_lane(req: &LaneRequest, may_exec: &dyn Fn(&Path) -> bool) -> BuildLane {
    let lane_in = |checkout: &Path, name: &str| Lane {
        checkout: checkout.to_path_buf(),
        rel: req.rel.to_path_buf(),
        subdir: req.subdir.to_string(),
        name: name.to_string(),
    };
    let own_target = req.checkout.join(req.rel).join(PROJECT_TARGET_DIR);
    match req.track_name {
        Some(name) => {
            let lane = lane_in(req.checkout, name);
            if may_exec(&lane.dir()) {
                return BuildLane::Routed {
                    lane,
                    rule: LaneRule::Own,
                };
            }
        }
        None if may_exec(&own_target) => return BuildLane::Default,
        None => {}
    }
    let Some(main) = mur_common::worktree::main_checkout_of(req.checkout) else {
        return BuildLane::NoLane { grant: own_target };
    };
    let name = match req.track_name {
        Some(n) => Some(n.to_string()),
        None => mur_common::worktree::admin_id_of(req.checkout),
    };
    let Some(name) = name else {
        return BuildLane::NoLane { grant: own_target };
    };
    let lane = lane_in(&main, &name);
    if may_exec(&lane.dir()) {
        return BuildLane::Routed {
            lane,
            rule: LaneRule::MainCheckout,
        };
    }
    BuildLane::NoLane {
        grant: lane.target(),
    }
}

/// The Cargo workspace root holding `start`, relative to `checkout`: the
/// outermost directory from `start` up to `checkout` (inclusive) that has a
/// `Cargo.toml`. A workspace encloses its members, so the outermost one is
/// the root Cargo builds from. `None` outside `checkout` or with no manifest.
///
/// `.cargo/config.toml`'s `build.target-dir` is not consulted (spec Q3).
pub fn workspace_rel(checkout: &Path, start: &Path) -> Option<PathBuf> {
    let rel = start.strip_prefix(checkout).ok()?;
    let mut found = None;
    for anc in rel.ancestors() {
        if checkout.join(anc).join(CARGO_MANIFEST).is_file() {
            found = Some(anc.to_path_buf());
        }
    }
    found
}

#[cfg(test)]
#[path = "lane_tests.rs"]
mod tests;
