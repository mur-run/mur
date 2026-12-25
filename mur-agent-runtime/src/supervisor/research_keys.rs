//! Pre-seal read of the research gateway's search-provider keys.
//!
//! Once the sandbox seals, neither this process nor the gateway it spawns can
//! reach the Keychain or `~/.mur/secrets/`. The keys are read here and cached;
//! `protocol::mcp_client::research_keys` hands them to the gateway over an
//! inherited pipe. Bounded and prompt-once, by the same rules as `browser_key`.

use mur_common::agent::McpServerEntry;
use mur_common::research_keys::{HandedKeys, is_gateway_command, sealed_off_refs};
use mur_common::research_provider::SearchProvider;
use mur_common::secret::{SecretRef, keychain_pending};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tracing::{info, warn};

/// The refs config.yaml named at seal time. Only these are ever handed over,
/// so a later config edit cannot redirect another cached secret to the gateway.
static SEALED_REFS: OnceLock<Vec<SecretRef>> = OnceLock::new();

/// Marker name for a Keychain prompt nobody has answered yet.
fn pending_name(p: SearchProvider) -> String {
    format!("RESEARCH_KEY_{}", p.slug().to_ascii_uppercase())
}

/// The keys to read: none unless this agent will spawn the gateway.
fn wanted(entries: &[McpServerEntry], config_yaml: &str) -> Vec<(SearchProvider, SecretRef)> {
    if entries.iter().any(|e| is_gateway_command(&e.command)) {
        sealed_off_refs(config_yaml)
    } else {
        Vec::new()
    }
}

/// Cache the configured keys. Never fails startup: a miss leaves the gateway
/// to resolve the ref itself, the behaviour before this existed.
pub(super) fn cache_before_seal(
    entries: &[McpServerEntry],
    mur_home: &Path,
    agent_home: &Path,
    agent: &str,
    timeout: Duration,
) {
    let yaml = std::fs::read_to_string(mur_home.join("config.yaml")).unwrap_or_default();
    let wanted = wanted(entries, &yaml);
    for (provider, r) in &wanted {
        cache_one(*provider, r, agent_home, agent, timeout);
    }
    let _ = SEALED_REFS.set(wanted.into_iter().map(|(_, r)| r).collect());
}

fn cache_one(
    provider: SearchProvider,
    r: &SecretRef,
    agent_home: &Path,
    agent: &str,
    timeout: Duration,
) {
    let name = pending_name(provider);
    if keychain_pending::is_pending(agent_home, &name) {
        warn!(
            agent,
            %provider,
            "skipping this search key: an earlier start is still waiting for keychain \
             approval. Choose Always Allow, then run `mur agent restart {agent}` \
             (or `mur agent start {agent}` if it is stopped)"
        );
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let probe = r.clone();
    // pre-seal leaf thread: must never spawn a child or a thread (not under Landlock; see supervisor::seal).
    std::thread::spawn(move || {
        let _ = tx.send(mur_common::secret::cache_before_seal(&probe));
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(())) => info!(%provider, "search key resolved before sandbox seal"),
        Ok(Err(e)) => warn!(
            %provider,
            error = %e,
            "could not read this search key before sealing; web search will do without \
             it. Check it with `mur deep-research secret --list`"
        ),
        Err(_) => {
            warn!(
                %provider,
                agent,
                timeout_secs = timeout.as_secs(),
                "keychain did not answer for this search key in time, most likely an \
                 authorisation prompt nobody is there to click. Choose Always Allow, \
                 then run `mur agent restart {agent}`"
            );
            if let Err(e) = keychain_pending::mark(agent_home, &name) {
                warn!(error = %e, "could not record the pending keychain prompt");
            }
        }
    }
}

/// The keys cached before the seal, by ref. Looked up at each spawn, so a
/// prompt answered after the timeout still counts.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn sealed_keys() -> HandedKeys {
    use secrecy::ExposeSecret;
    SEALED_REFS
        .get()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let v = r.resolve_preseal_cached()?;
            Some((r.to_string(), v.expose_secret().to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = "research_gateway:\n  brave_api_key_ref: keychain:mur/brave\n";

    fn entry(command: &str) -> McpServerEntry {
        McpServerEntry {
            name: "x".into(),
            command: command.into(),
            ..Default::default()
        }
    }

    #[test]
    fn only_an_agent_with_the_gateway_reads_the_keys() {
        assert_eq!(wanted(&[entry("mur-research-gateway")], YAML).len(), 1);
        assert!(wanted(&[entry("mur-mcp-server")], YAML).is_empty());
        assert!(wanted(&[], YAML).is_empty());
    }

    /// `keychain_pending` refuses names it considers unsafe; a refused marker
    /// would mean a prompt on every crash-loop respawn.
    #[test]
    fn every_provider_has_a_markable_pending_name() {
        let home = tempfile::tempdir().unwrap();
        for p in SearchProvider::all() {
            keychain_pending::mark(home.path(), &pending_name(p)).unwrap();
            assert!(keychain_pending::is_pending(home.path(), &pending_name(p)));
        }
    }

    /// Cache to handover, through a `file:` ref so no Keychain is involved.
    #[cfg(unix)]
    #[test]
    fn a_key_read_before_the_seal_is_available_after_it() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let key = home.path().join("brave.key");
        std::fs::write(&key, "bsa-file").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let r = format!("file:{}", key.display());
        std::fs::write(
            home.path().join("config.yaml"),
            format!("research_gateway:\n  brave_api_key_ref: {r}\n"),
        )
        .unwrap();
        cache_before_seal(
            &[entry("mur-research-gateway")],
            home.path(),
            home.path(),
            "a",
            Duration::from_secs(10),
        );
        std::fs::remove_file(&key).unwrap();
        assert_eq!(
            sealed_keys(),
            HandedKeys::from([(r, "bsa-file".to_string())])
        );
    }
}
