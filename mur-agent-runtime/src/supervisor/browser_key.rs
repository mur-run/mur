//! Pre-seal read of the browser profile state key (#2369).
//!
//! A live-browser MCP child (`mur browser record --mode live --profile …`)
//! decrypts its saved profile at startup and re-encrypts the rotated session
//! at exit with an age identity kept in the OS Keychain. Once the sandbox
//! seals, the Keychain is unreachable from this process and every child, so
//! the key is read here and cached; `protocol::mcp_client::state_key` hands
//! it to the matching child over an inherited pipe.
//!
//! Same rules as the user secrets in `seal.rs`: bounded on its own thread (an
//! unauthorised item raises a modal prompt that blocks until clicked), and a
//! timed-out prompt is recorded with `keychain_pending` so a crash loop does
//! not raise it again on every start.

use mur_common::agent::McpServerEntry;
use mur_common::browser_state_key::{PENDING_NAME, is_live_browser, keychain_ref};
use mur_common::secret::{SecretError, keychain_pending};
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};

/// Whether the key must be read before the seal: any enabled live browser,
/// bound to a profile or not. A profile added to an existing live entry takes
/// effect on the next turn without a restart (`mur-core` `live_effect`), and
/// by then the Keychain is out of reach (#2369 review).
fn needs_key(entries: &[McpServerEntry]) -> bool {
    entries.iter().any(|e| is_live_browser(&e.args))
}

/// The entries the seal checks for a live browser: the ones this agent will
/// actually spawn. Over `enabled_mcp_servers`, so a Hub GUI entry (#2533),
/// which is never spawned, never makes the seal read the Keychain. `seal.rs`
/// calls this, so the test below exercises the production path (#2675).
pub(super) fn key_entries(profile: &mur_common::AgentProfile) -> Vec<McpServerEntry> {
    profile.enabled_mcp_servers()
}

/// Cache the key before the seal when [`needs_key`]. Never fails startup: a
/// miss leaves the child to try the Keychain itself, which is exactly the
/// behaviour before this existed. `timeout` is the caller's: longer when a
/// person just started the agent and can answer a prompt.
pub(super) fn cache_before_seal(
    entries: &[McpServerEntry],
    agent_home: &Path,
    agent: &str,
    timeout: Duration,
) {
    if !needs_key(entries) {
        return;
    }
    if keychain_pending::is_pending(agent_home, PENDING_NAME) {
        warn!(
            agent,
            "skipping the browser state key: an earlier start is still waiting for \
             keychain approval. Choose Always Allow, then run `mur agent restart {agent}` \
             (or `mur agent start {agent}` if it is stopped)"
        );
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    // pre-seal leaf thread: must never spawn a child or a thread (not under Landlock; see supervisor::seal).
    std::thread::spawn(move || {
        let _ = tx.send(mur_common::secret::cache_before_seal(&keychain_ref()));
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(())) => info!("browser state key resolved before sandbox seal"),
        Ok(Err(e)) if is_absent(&e) => info!(
            "no browser state key in the keychain yet: no profile has been saved on \
             this machine, so there is nothing to decrypt. Public pages work as is; \
             `mur browser auth <site>` creates the key when a site needs a login"
        ),
        Ok(Err(e)) => warn!(
            error = %e,
            "could not read the browser state key before sealing; a live browser with \
             a saved profile will fail to decrypt it — run `mur browser auth <site>` \
             outside the agent first"
        ),
        Err(_) => {
            warn!(
                timeout_secs = timeout.as_secs(),
                agent,
                "keychain did not answer for the browser state key in time — most likely \
                 an authorisation prompt nobody is there to click. Run `mur agent \
                 runtime-doctor --fix` once so the runtime stops needing that prompt, \
                 then `mur agent restart {agent}`"
            );
            if let Err(e) = keychain_pending::mark(agent_home, PENDING_NAME) {
                warn!(error = %e, "could not record the pending keychain prompt");
            }
        }
    }
}

/// The key was never created: no profile has been saved on this machine.
/// That is the normal state for an agent that only reads public pages, not a
/// failure to report (#2369 review).
fn is_absent(e: &SecretError) -> bool {
    matches!(e, SecretError::KeychainNotFound { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(args: &[&str]) -> McpServerEntry {
        McpServerEntry {
            name: "browser".into(),
            command: "mur".into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// A live browser with no profile yet still gets the key read pre-seal:
    /// `--profile` can be added to it hot, after the Keychain is gone.
    #[test]
    fn a_live_browser_without_a_profile_still_needs_the_key() {
        assert!(needs_key(&[entry(&[
            "browser", "record", "--run", "live-a", "--mode", "live"
        ])]));
        assert!(needs_key(&[entry(&[
            "browser",
            "record",
            "--mode",
            "live",
            "--profile",
            "g"
        ])]));
        assert!(!needs_key(&[entry(&["serve"])]));
        assert!(!needs_key(&[]));
    }

    /// #2533 / #2675: a live-browser entry that launches the Hub GUI is never
    /// spawned, so it must not make the seal read the Keychain. Goes through
    /// [`key_entries`], the helper `seal.rs` calls, so a regression back to
    /// the raw `mcp_servers` fails here. The control case proves the helper
    /// does not simply drop every live browser.
    #[test]
    fn a_hub_gui_live_browser_entry_does_not_need_the_key() {
        let live_args = ["browser", "record", "--mode", "live"];
        let mut hub = entry(&live_args);
        hub.command = "/Applications/MUR Hub/mur-hub-gui".into();
        let mut profile = mur_common::agent::AgentProfile::default_for_tests();
        profile.mcp_servers = vec![hub];
        assert!(
            needs_key(&profile.mcp_servers),
            "raw list must still see it"
        );
        assert!(!needs_key(&key_entries(&profile)));

        profile.mcp_servers.push(entry(&live_args));
        assert!(needs_key(&key_entries(&profile)));
    }

    /// A missing key is "no profile saved yet", not an error; anything else
    /// (locked keychain, denied access) still warns.
    #[test]
    fn only_a_missing_key_is_treated_as_absent() {
        assert!(is_absent(&SecretError::KeychainNotFound {
            service: "s".into(),
            account: "a".into(),
        }));
        assert!(!is_absent(&SecretError::KeychainBackend("locked".into())));
    }
}
