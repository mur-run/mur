//! Session-end write-back of a live session's login state (#2360).
//!
//! One profile: the export goes back whole (`refresh_profile`). Several: it
//! is split per profile by host (`refresh_profiles`) — even when only one of
//! them is still a target — and anything two profiles both cover is dropped
//! from both and reported on next use (`mur_browser::abandon`), instead of
//! the merged session not being written back at all.

use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::Result;
use mur_browser::left_out::LeftOutHook;
use mur_browser::merge::LeftOut;
use mur_browser::{abandon, paths, pending, refresh, split, state::StateKeyStore};
use std::time::Instant;

use super::bind_plan::profile_domains;
use super::live_state::{InjectedState, explain_left_out, unique};
use super::read_profile_meta;

/// One session's state cycle around `session`: give it the path its browser
/// exports to on exit, then write that export back to the profiles it loaded
/// (`injected`, from [`super::live_state::prepare`]) with `store`.
///
/// `session` is the running proxy in production (`run_stdio_exporting`).
/// Split out of `record` so the load → export → write-back cycle, and two
/// generations of it back to back (#2543), run under test with a fake server
/// and an in-memory key store (#2562). The export and the write-back share
/// one stop window: the export is bounded by `EXPORT_TIMEOUT` inside the
/// proxy, the write-back by `WRITEBACK_BUDGET` from when it starts (#2360).
///
/// `hook` reaches `session` wrapped so the agent hears about any profile that
/// was left out (#3208); wrapping it here means no caller can forget to.
pub(super) async fn around_session<H, F, Fut>(
    mur_home: &Path,
    profiles: &[String],
    injected: Option<&mut InjectedState>,
    store: &impl StateKeyStore,
    hook: H,
    session: F,
) -> Result<()>
where
    F: FnOnce(LeftOutHook<H>, Option<PathBuf>) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let left_out = injected.as_deref().map_or(&[][..], InjectedState::left_out);
    let targets = targets(mur_home, profiles, left_out);
    let scratch = match targets.sites.is_empty() {
        false => Some(refresh::scratch_dir(mur_home)?),
        true => None,
    };
    let export = scratch.as_ref().map(|dir| refresh::export_path(dir.path()));
    let hook = explain_left_out(injected.as_deref(), hook);
    let result = session(hook, export.clone()).await;
    let loaded = injected.map(InjectedState::take_loaded).unwrap_or_default();
    if let Some(export) = &export {
        let deadline = Instant::now() + refresh::WRITEBACK_BUDGET;
        write_back(mur_home, &targets, loaded, export, deadline, store);
    }
    drop(scratch);
    result
}

/// Profiles a session will write back to, with the domains its split uses.
pub(super) struct Targets {
    pub(super) sites: Vec<(String, Vec<String>)>,
    /// The session loaded several profiles, so its export is merged and must
    /// be split even if fewer targets remain: writing it whole into one
    /// profile would save the others' logins there (#2263).
    pub(super) merged: bool,
    /// Profiles bound but not loaded (#3208), with their declared domains and
    /// the hosts of their saved login. Split into, so their logins land in no
    /// other profile, and never written.
    pub(super) left_out: Vec<(String, Vec<String>)>,
}

/// A profile whose metadata names no usable domain cannot be split into and
/// is left out (logged); the bind-time check normally refuses such a profile.
pub(super) fn targets(mur_home: &Path, profiles: &[String], left_out: &[LeftOut]) -> Targets {
    let declared = |site: &str| {
        read_profile_meta(&paths::profile_meta(mur_home, site))
            .ok()
            .and_then(|m| profile_domains(&m))
    };
    let profiles = unique(profiles);
    let merged = profiles.len() > 1;
    let sites = profiles
        .into_iter()
        .filter(|site| left_out.iter().all(|l| l.site != **site))
        .filter_map(|site| {
            let domains = declared(site);
            if domains.is_none() {
                tracing::warn!(
                    site,
                    "browser profile names no domain; its session is not written back"
                );
            }
            Some((site.clone(), domains?))
        })
        .collect();
    Targets {
        sites,
        merged,
        left_out: left_out
            .iter()
            .map(|l| {
                let mut domains = declared(&l.site).unwrap_or_default();
                domains.extend(l.hosts.iter().cloned());
                (l.site.clone(), domains)
            })
            .collect(),
    }
}

/// Write `export` back to every target, logging each result. `loaded` is
/// what the session loaded (watermarks and pending markers); every lock wait
/// ends at `deadline`.
pub(super) fn write_back(
    mur_home: &Path,
    targets: &Targets,
    loaded: Vec<pending::Loaded>,
    export: &Path,
    deadline: Instant,
    store: &impl StateKeyStore,
) {
    let now = chrono::Utc::now();
    match targets.sites.as_slice() {
        [] => {
            let _ = std::fs::remove_file(export);
        }
        [(site, _)] if !targets.merged => {
            let mine = loaded.into_iter().find(|l| &l.site == site);
            refresh::report(
                site,
                refresh::refresh_profile(mur_home, site, mine, export, now, store, deadline),
            )
        }
        many => {
            fn split_targets(sites: &[(String, Vec<String>)]) -> Vec<split::Target<'_>> {
                sites
                    .iter()
                    .map(|(site, domains)| split::Target { site, domains })
                    .collect()
            }
            for (site, result) in refresh::refresh_profiles(
                mur_home,
                &split_targets(many),
                &split_targets(&targets.left_out),
                loaded,
                export,
                now,
                store,
                deadline,
            ) {
                refresh::report(&site, result);
            }
        }
    }
}

/// Pending notices for `profiles` (show-once): each is logged at session
/// start so it reaches the agent log, and returned for the caller.
pub(super) fn startup_notices(mur_home: &Path, profiles: &[String]) -> Vec<String> {
    let notices = abandon::take_notices(mur_home, profiles);
    for n in &notices {
        tracing::warn!("{n}");
    }
    notices
}

/// `mur browser status` suffix for a profile with an unshown notice.
pub(super) fn status_suffix(mur_home: &Path, site: &str) -> Result<Option<&'static str>> {
    Ok(abandon::pending(mur_home, site)?
        .map(|_| " — last session's login not saved; shown on next use"))
}

#[cfg(test)]
#[path = "writeback_tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "session_cycle_tests.rs"]
mod session_cycle_tests;

#[cfg(all(test, unix))]
#[path = "conflict_session_tests.rs"]
mod conflict_session_tests;
