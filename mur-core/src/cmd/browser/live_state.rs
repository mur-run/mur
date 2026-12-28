//! Session injection for recorded and live sessions.
//!
//! Replay decrypts a saved profile and hands Playwright
//! `--storage-state=<file>`; `mur browser record` took the same
//! `--profile <site>` flag and then ignored it, so every navigation arrived
//! with no cookies and the site bounced it to its login page. Granting a
//! branded Chrome.app does not change that — the state was never passed to
//! the launch at all.
//!
//! The decrypted copy lives in a 0600 temp file that is unlinked when the
//! returned guard drops, exactly as in `cmd::browser::replay`: Playwright
//! reads it once during launch, so it only has to outlive the spawn.
//!
//! Several profiles (#2263) are decrypted one by one and joined by
//! [`mur_browser::merge::merge_states`] into the single file Playwright
//! accepts. Profiles that hold a session for the same host are left out and
//! reported; the others still launch (#3208).

use anyhow::{Context, Result};
use mur_browser::left_out::{LeftOutHook, notice};
use mur_browser::merge::{Conflict, LeftOut};
use mur_browser::recorder::Mode;
use mur_browser::{abandon, paths, pending, state::StateKeyStore};
use std::path::Path;
use std::time::Instant;

use super::bind_plan::profile_hosts;
use super::read_profile_meta;

/// A decrypted storage-state file, removed on drop, and what the session
/// loaded from each profile (its write-back watermark and pending marker,
/// [`mur_browser::pending`]).
#[derive(Debug)]
pub struct InjectedState {
    file: tempfile::NamedTempFile,
    loaded: Vec<pending::Loaded>,
    conflicts: Vec<Conflict>,
    left_out: Vec<LeftOut>,
    /// Hosts the left-out profiles are declared for, and those the loaded
    /// ones are for. Empty without a conflict.
    left_out_sites: Vec<String>,
    loaded_sites: Vec<String>,
}

impl InjectedState {
    /// Bound profiles this session did not load; it must not write to them.
    pub fn left_out(&self) -> &[LeftOut] {
        &self.left_out
    }

    /// `--storage-state=<path>` for the launch.
    pub fn arg(&self) -> String {
        format!("--storage-state={}", self.file.path().display())
    }

    /// Hand the loaded profiles to the write-back.
    pub fn take_loaded(&mut self) -> Vec<pending::Loaded> {
        std::mem::take(&mut self.loaded)
    }
}

/// `sites` with repeats dropped: `--profile a --profile a` is one profile, not
/// two that conflict with each other.
pub(super) fn unique(sites: &[String]) -> Vec<&String> {
    let mut seen = std::collections::HashSet::new();
    sites.iter().filter(|s| seen.insert(*s)).collect()
}

/// Decrypt the saved state of every profile in `sites` for a live launch and
/// merge them into one file. `None` for no profile — a live session without
/// one is legitimate (public pages), so this is not an error. An unreadable
/// profile IS an error: silently launching without a session is what
/// produced the login-page bounce this exists to fix.
///
/// `store` holds the state key; the caller's composition root picks it (the
/// Keychain in production), so the same path runs under test (#2562).
pub fn prepare(
    mur_home: &Path,
    sites: &[String],
    store: &impl StateKeyStore,
) -> Result<Option<InjectedState>> {
    if sites.is_empty() {
        return Ok(None);
    }
    let sites = unique(sites);
    let mut states: Vec<Vec<u8>> = Vec::with_capacity(sites.len());
    let mut loaded = Vec::with_capacity(sites.len());
    for site in &sites {
        let path = paths::profile_state(mur_home, site);
        // Check for the file before touching the Keychain: a profile that was
        // never saved is the common case, and decrypting first would make it
        // an opaque key-access failure (and, on a locked/headless Keychain, a
        // hang).
        if !path.exists() {
            anyhow::bail!(
                "no saved browser profile {site:?} for live mode ({}) — run `mur browser auth {site} --url <login url>` first",
                path.display()
            );
        }
        let deadline = Instant::now() + abandon::LOCK_WAIT;
        let (one, state) = pending::load(mur_home, site, store, deadline)
            .with_context(|| {
                format!(
                    "decrypt browser profile {site:?} for live mode ({}) — run `mur browser auth {site} --url <login url>` first",
                    path.display()
                )
            })?;
        loaded.push(one);
        states.push(state);
    }
    let parts: Vec<mur_browser::merge::Part<'_>> = sites
        .iter()
        .zip(&states)
        .map(|(site, state)| mur_browser::merge::Part {
            site,
            state: state.as_slice(),
        })
        .collect();
    let merged = mur_browser::merge::merge_states(&parts)
        .context("merge the bound browser profiles into one live session")?;
    drop(parts);
    drop(states);
    // Dropping what was loaded from them clears their write-back markers:
    // nothing is pending on a profile this session does not use.
    loaded.retain(|l| merged.left_out.iter().all(|o| o.site != l.site));
    report_left_out(mur_home, &merged.conflicts, &merged.left_out);
    let (mut left_out_sites, mut loaded_sites) = (Vec::new(), Vec::new());
    if !merged.conflicts.is_empty() {
        for site in sites {
            let hosts = read_profile_meta(&paths::profile_meta(mur_home, site))
                .ok()
                .and_then(|m| profile_hosts(&m))
                .unwrap_or_default();
            if merged.left_out.iter().any(|l| l.site == *site) {
                left_out_sites.extend(hosts.declared);
            } else {
                loaded_sites.extend(hosts.declared.into_iter().chain(hosts.saved));
            }
        }
    }
    // 0600 by construction, unlinked on drop.
    let mut file = tempfile::Builder::new()
        .prefix("mur-browser-live-state-")
        .suffix(".json")
        .tempfile()?;
    std::io::Write::write_all(&mut file, &merged.state)?;
    Ok(Some(InjectedState {
        file,
        loaded,
        conflicts: merged.conflicts,
        left_out: merged.left_out,
        left_out_sites,
        loaded_sites,
    }))
}

/// Tell the user which profiles were left out: in the agent log, and in `mur
/// browser status`, which reads the hosts recorded here for older profiles.
fn report_left_out(mur_home: &Path, conflicts: &[Conflict], left_out: &[LeftOut]) {
    if conflicts.is_empty() {
        return;
    }
    for line in notice(conflicts).lines() {
        tracing::warn!("{line}");
    }
    for one in left_out {
        let deadline = Instant::now() + abandon::LOCK_WAIT;
        if let Err(error) =
            mur_browser::auth::backfill_state_hosts(mur_home, &one.site, &one.hosts, deadline)
        {
            tracing::warn!(site = %one.site, error = %format!("{error:#}"), "could not record a browser profile's hosts");
        }
    }
}

/// `hook`, also telling the agent which profiles `state` left out.
pub fn explain_left_out<H>(state: Option<&InjectedState>, hook: H) -> LeftOutHook<H> {
    match state {
        Some(s) => LeftOutHook::new(hook, &s.conflicts, &s.left_out)
            .with_sites(s.left_out_sites.clone(), s.loaded_sites.clone()),
        None => LeftOutHook::new(hook, &[], &[]),
    }
}

/// The token-bearing Playwright config for a live session, or `None` for the
/// recording modes. `proxy_env` is the runtime's `HTTPS_PROXY` value; live
/// mode fails closed without it (D1) rather than launching unproxied.
pub(super) fn live_config_for(
    mode: Mode,
    proxy_env: Option<&str>,
) -> Result<Option<mur_browser::live_proxy::ConfigFile>> {
    match mode {
        Mode::Live => {
            let creds = mur_browser::live_proxy::parse_proxy_url(proxy_env)
                .context("live mode needs the runtime's egress proxy")?;
            Ok(Some(mur_browser::live_proxy::ConfigFile::write(
                &std::env::temp_dir(),
                &creds,
            )?))
        }
        Mode::Test | Mode::Automation => Ok(None),
    }
}

/// Flags that already decide where the profile lives, so MUR must not add
/// `--isolated` on top: `--user-data-dir` is the persistent alternative and
/// the two are mutually exclusive.
const PROFILE_FLAGS: [&str; 2] = ["--isolated", "--user-data-dir"];

/// The launch args contributed by `state`: nothing without a profile,
/// otherwise the storage-state flag plus `--isolated` when nothing in `args`
/// has already chosen a profile mode.
///
/// `--isolated` is not optional decoration. `@playwright/mcp` documents
/// `--storage-state` as "the storage state file **for isolated sessions**":
/// in persistent mode the flag is ignored, so injecting without it silently
/// launches with no cookies — the login-page bounce all over again. Live mode
/// already passes `--isolated` itself; this is what makes test and automation
/// recording work against a logged-in area.
pub fn args(state: Option<&InjectedState>, args_so_far: &[String]) -> Vec<String> {
    let Some(state) = state else {
        return Vec::new();
    };
    let mut out = vec![state.arg()];
    if !args_so_far.iter().any(|a| {
        PROFILE_FLAGS
            .iter()
            .any(|f| a == f || a.starts_with(&format!("{f}=")))
    }) {
        out.push("--isolated".to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mur_browser::state::KeychainStateKeyStore;

    /// The runtime (via `mur_common`) and the browser child (via `mur_browser`)
    /// name the same Keychain item and the same handover env var; neither
    /// crate depends on the other, so this is where a drift is caught (#2369).
    #[test]
    fn state_key_handover_constants_agree_across_crates() {
        use mur_common::browser_state_key as rt;
        assert_eq!(rt::KEYCHAIN_SERVICE, mur_browser::broker::KEYCHAIN_SERVICE);
        assert_eq!(rt::KEYCHAIN_ACCOUNT, mur_browser::state::STATE_KEY_ACCOUNT);
        assert_eq!(rt::FD_ENV, mur_browser::state::STATE_KEY_FD_ENV);
    }

    #[test]
    fn no_profile_injects_nothing() {
        let home = tempfile::tempdir().unwrap();
        let state = prepare(home.path(), &[], &KeychainStateKeyStore).unwrap();
        assert!(state.is_none());
        assert!(args(state.as_ref(), &[]).is_empty());
    }

    /// A named profile that cannot be read must fail loudly: launching without
    /// the session is the bug, not the fallback.
    #[test]
    fn missing_profile_is_an_error_not_a_silent_skip() {
        let home = tempfile::tempdir().unwrap();
        // The file check runs before the store is asked, so the Keychain is
        // never touched here.
        let err = prepare(home.path(), &["nope".to_owned()], &KeychainStateKeyStore).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("mur browser auth nope"), "{text}");
    }

    /// The state file lives in its own fresh directory rather than loose in
    /// the shared system temp dir, where a Windows runner once refused the
    /// create with `Access is denied` (os error 5). The returned `TempDir`
    /// must outlive the state, so callers bind it.
    fn fake_state() -> (tempfile::TempDir, InjectedState) {
        let dir = tempfile::tempdir().unwrap();
        let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        (
            dir,
            InjectedState {
                file,
                loaded: Vec::new(),
                conflicts: Vec::new(),
                left_out: Vec::new(),
                left_out_sites: Vec::new(),
                loaded_sites: Vec::new(),
            },
        )
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|a| (*a).to_owned()).collect()
    }

    /// `--storage-state` is only honoured for isolated sessions, so an
    /// injection with no profile mode chosen must bring `--isolated` along.
    #[test]
    fn injection_adds_isolated_when_nothing_chose_a_profile_mode() {
        let (_dir, state) = fake_state();
        let out = args(Some(&state), &s(&["--headless"]));
        assert!(
            out.iter().any(|a| a.starts_with("--storage-state=")),
            "{out:?}"
        );
        assert!(out.contains(&"--isolated".to_owned()), "{out:?}");
    }

    #[test]
    fn injection_does_not_repeat_isolated() {
        let (_dir, state) = fake_state();
        let out = args(Some(&state), &s(&["--isolated"]));
        assert!(!out.contains(&"--isolated".to_owned()), "{out:?}");
    }

    /// `--user-data-dir` is the persistent alternative to `--isolated`;
    /// passing both makes @playwright/mcp refuse to launch.
    #[test]
    fn explicit_user_data_dir_suppresses_isolated() {
        let (_dir, state) = fake_state();
        for form in [
            s(&["--user-data-dir", "/tmp/p"]),
            s(&["--user-data-dir=/tmp/p"]),
        ] {
            let out = args(Some(&state), &form);
            assert!(!out.contains(&"--isolated".to_owned()), "{out:?}");
            assert_eq!(out.len(), 1, "{out:?}");
        }
    }
}
