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
/// A config that cannot be read or parsed also gives none, with a warning. A
/// missing one is normal and stays silent.
fn wanted(entries: &[McpServerEntry], config: &Path) -> Vec<(SearchProvider, SecretRef)> {
    if !entries.iter().any(|e| is_gateway_command(&e.command)) {
        return Vec::new();
    }
    let refs = match std::fs::read_to_string(config) {
        Ok(yaml) => sealed_off_refs(&yaml),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => Err(e.into()),
    };
    refs.unwrap_or_else(|e| {
        warn!(
            config = %config.display(),
            error = %e,
            "could not read the search keys configured here; web search will do \
             without them. Fix the file, then restart this agent"
        );
        Vec::new()
    })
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
    let wanted = wanted(entries, &mur_home.join("config.yaml"));
    for (provider, r) in &wanted {
        let probe = r.clone();
        cache_one(*provider, agent_home, agent, timeout, move || {
            mur_common::secret::cache_before_seal(&probe)
        });
    }
    let _ = SEALED_REFS.set(wanted.into_iter().map(|(_, r)| r).collect());
}

/// Run `read` for one key, bounded by `timeout`, unless an earlier prompt for
/// it is still unanswered.
fn cache_one<E: std::fmt::Display + Send + 'static>(
    provider: SearchProvider,
    agent_home: &Path,
    agent: &str,
    timeout: Duration,
    read: impl FnOnce() -> Result<(), E> + Send + 'static,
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
    // pre-seal leaf thread: must never spawn a child or a thread (not under Landlock; see supervisor::seal).
    std::thread::spawn(move || {
        let _ = tx.send(read());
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
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config.yaml");
        let gateway = [entry("mur-research-gateway")];
        assert!(wanted(&gateway, &config).is_empty(), "no config yet");
        std::fs::write(&config, YAML).unwrap();
        assert_eq!(wanted(&gateway, &config).len(), 1);
        assert!(wanted(&[entry("mur-mcp-server")], &config).is_empty());
        assert!(wanted(&[], &config).is_empty());
        std::fs::write(&config, "a: [b").unwrap();
        assert!(wanted(&gateway, &config).is_empty(), "broken config");
    }

    /// One unanswered prompt per key: the start that times out records it, and
    /// the next start does not read (so does not prompt) again until cleared.
    #[test]
    fn a_timed_out_key_is_marked_and_skipped_until_cleared() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, mpsc};
        let home = tempfile::tempdir().unwrap();
        let p = SearchProvider::Brave;
        let name = pending_name(p);

        // Unanswered: blocks until `answer` is dropped at the end of the test.
        let (answer, prompt) = mpsc::channel::<()>();
        cache_one(p, home.path(), "a", Duration::from_millis(20), move || {
            let _ = prompt.recv();
            Ok::<_, String>(())
        });
        assert!(keychain_pending::is_pending(home.path(), &name));

        let reads = Arc::new(AtomicUsize::new(0));
        let start = || {
            let reads = reads.clone();
            cache_one(p, home.path(), "a", Duration::from_secs(10), move || {
                reads.fetch_add(1, Ordering::SeqCst);
                Ok::<_, String>(())
            });
        };
        start();
        assert_eq!(reads.load(Ordering::SeqCst), 0, "must not prompt again");
        assert!(keychain_pending::clear(home.path(), &name));
        start();
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert!(!keychain_pending::is_pending(home.path(), &name));
        drop(answer);
    }

    /// Only an unanswered prompt is remembered; a plain failure is retried.
    #[test]
    fn a_failed_read_leaves_no_marker() {
        let home = tempfile::tempdir().unwrap();
        let p = SearchProvider::Brave;
        cache_one(p, home.path(), "a", Duration::from_secs(10), || {
            Err("no such item")
        });
        assert!(!keychain_pending::is_pending(home.path(), &pending_name(p)));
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
