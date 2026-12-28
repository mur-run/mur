//! Handing search-provider keys to a sealed `mur-research-gateway` child.
//!
//! The gateway reads `research_gateway.<slug>_api_key_ref` itself. Spawned by
//! an agent it inherits the agent's sandbox, where neither the OS Keychain nor
//! `~/.mur/secrets/` is reachable, so the ref never resolves and search drops
//! to keyless DuckDuckGo. The runtime therefore reads the keys before it seals
//! and passes them to the gateway through an inherited pipe whose fd number is
//! named by [`FD_ENV`]: the same handover as [`crate::browser_state_key`], and
//! a pipe for the same reason (an env var is readable by other same-user
//! processes).
//!
//! The payload is one line of JSON mapping each `SecretRef` string to its
//! value. Keyed by ref, not by provider, so a key is only used while
//! config.yaml still points at the ref it was read from: clearing or changing
//! the ref never leaves the old key in use.

use crate::research_provider::SearchProvider;
use crate::secret::SecretRef;
use std::collections::BTreeMap;
use std::path::Path;

/// Env var naming the inherited read end of the pipe carrying the keys.
pub const FD_ENV: &str = "MUR_RESEARCH_KEYS_FD";

/// The gateway's executable. Exact names, never a prefix.
pub const GATEWAY_NAMES: &[&str] = &["mur-research-gateway", "mur-research-gateway.exe"];

/// Upper bound on the payload, newline included. The runtime writes it before
/// the child exists to drain it, so it must fit in the pipe buffer; 4 KiB is
/// far more than four API keys need.
pub const MAX_PAYLOAD: usize = 4096;

/// `SecretRef` string to key value.
pub type HandedKeys = BTreeMap<String, String>;

fn is_gateway_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| GATEWAY_NAMES.contains(&n))
}

/// Whether an MCP entry's `command` names the gateway. Decides whether the
/// keys are read before the seal; it is not proof of what will run, see
/// [`is_installed_gateway`].
pub fn is_gateway_command(command: &str) -> bool {
    is_gateway_name(Path::new(command.trim()))
}

/// Whether `program`, the file the spawn will exec, is the gateway installed
/// in `install_dir`. Only then are keys handed over. Same trust anchor as
/// [`crate::browser_state_key::is_installed_cli`].
pub fn is_installed_gateway(program: &Path, install_dir: &Path) -> bool {
    program
        .canonicalize()
        .is_ok_and(|f| is_gateway_name(&f) && f.parent() == Some(install_dir))
}

/// The provider refs in `config.yaml` text that a sealed gateway cannot
/// resolve itself: Keychain items and files. `env:` and `cmd:` refs are left
/// to the gateway, exactly as before.
///
/// Errors when the text is not valid YAML. The error gives only the position:
/// the parser's own message can quote the file, which may hold a plaintext key.
pub fn sealed_off_refs(config_yaml: &str) -> anyhow::Result<Vec<(SearchProvider, SecretRef)>> {
    let root: serde_yaml::Value =
        serde_yaml::from_str(config_yaml).map_err(|e| match e.location() {
            Some(at) => anyhow::anyhow!(
                "not valid YAML at line {} column {}",
                at.line(),
                at.column()
            ),
            None => anyhow::anyhow!("not valid YAML"),
        })?;
    let Some(block) = root.get("research_gateway") else {
        return Ok(Vec::new());
    };
    Ok(SearchProvider::all()
        .into_iter()
        .filter_map(|p| {
            let r: SecretRef = block.get(p.config_key_ref())?.as_str()?.parse().ok()?;
            matches!(r, SecretRef::Keychain { .. } | SecretRef::File(_)).then_some((p, r))
        })
        .collect())
}

/// Serialize `keys` to the newline-terminated line the gateway reads. Errors
/// when it would exceed [`MAX_PAYLOAD`]. The error never contains a key.
pub fn encode(keys: &HandedKeys) -> anyhow::Result<String> {
    let mut line = serde_json::to_string(keys)?;
    line.push('\n');
    if line.len() > MAX_PAYLOAD {
        anyhow::bail!("search keys exceed {MAX_PAYLOAD} bytes");
    }
    Ok(line)
}

/// Read the keys from the fd named by [`FD_ENV`], consuming and closing it.
///
/// The env value is not trusted to name our pipe: stdio is refused, and the fd
/// is inspected through a duplicate so anything that is not a pipe is left
/// alone. Reads to the newline, never to EOF, so a stray holder of the write
/// end cannot stall startup. Call at most once per process.
#[cfg(unix)]
pub fn read_handed_fd(raw: &str) -> anyhow::Result<HandedKeys> {
    use anyhow::{Context, bail};
    use std::io::{BufRead, Read};
    use std::os::fd::{BorrowedFd, FromRawFd};
    use std::os::unix::fs::FileTypeExt;
    let fd: i32 = raw.trim().parse().context("not an fd number")?;
    if fd <= 2 {
        bail!("fd {fd} is not a handed pipe");
    }
    // SAFETY: borrowed only for the dup, which fails cleanly (EBADF) when the
    // fd is not open.
    let probe = unsafe { BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .with_context(|| format!("fd {fd} is not open"))?;
    let is_pipe = std::fs::File::from(probe)
        .metadata()
        .with_context(|| format!("stat fd {fd}"))?
        .file_type()
        .is_fifo();
    if !is_pipe {
        bail!("fd {fd} is not a pipe; leaving it alone");
    }
    // SAFETY: the runtime opened this pipe for this process alone and nothing
    // else here refers to it.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut line = String::new();
    std::io::BufReader::new(file.take(MAX_PAYLOAD as u64))
        .read_line(&mut line)
        .context("read handed keys")?;
    if !line.ends_with('\n') {
        bail!("handed keys are empty or truncated");
    }
    // The serde error is dropped: it can quote the input, which is secret.
    serde_json::from_str(&line).map_err(|_| anyhow::anyhow!("handed keys are not valid JSON"))
}

#[cfg(not(unix))]
pub fn read_handed_fd(_raw: &str) -> anyhow::Result<HandedKeys> {
    anyhow::bail!("fd handover is unix-only")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_refs_a_sealed_gateway_cannot_reach_are_listed() {
        let yaml = "research_gateway:\n  brave_api_key_ref: keychain:mur/brave\n  \
                    tavily_api_key_ref: env:TAVILY\n  serpapi_api_key_ref: file:/k/serp\n  \
                    firecrawl_api_key_ref: \"cmd:pass show fc\"\n";
        let got: Vec<_> = sealed_off_refs(yaml)
            .unwrap()
            .into_iter()
            .map(|(p, r)| (p, r.to_string()))
            .collect();
        assert_eq!(
            got,
            vec![
                (SearchProvider::Brave, "keychain:mur/brave".to_string()),
                (SearchProvider::SerpApi, "file:/k/serp".to_string()),
            ]
        );
        for none in ["", "llm: {}\n", "research_gateway:\n  brave_api_key: x\n"] {
            assert!(sealed_off_refs(none).unwrap().is_empty(), "{none:?}");
        }
    }

    #[test]
    fn broken_yaml_is_an_error_that_never_quotes_the_file() {
        for broken in [
            "a: [b",
            "research_gateway:\n  brave_api_key: \"bsa-secret\n",
            "bsa-secret: 1\nbsa-secret: 2\n",
        ] {
            let e = format!("{:#}", sealed_off_refs(broken).unwrap_err());
            assert!(e.contains("not valid YAML"), "{e}");
            assert!(!e.contains("bsa-secret"), "{e}");
        }
    }

    #[test]
    fn gateway_is_matched_by_exact_name() {
        assert!(is_gateway_command("mur-research-gateway"));
        assert!(is_gateway_command("/opt/mur/bin/mur-research-gateway"));
        assert!(!is_gateway_command("mur-research-gateway-evil"));
        assert!(!is_gateway_command("/opt/mur-research-gateway/server"));
    }

    #[test]
    fn only_the_installed_gateway_is_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().canonicalize().unwrap();
        let gateway = install.join("mur-research-gateway");
        std::fs::write(&gateway, "").unwrap();
        assert!(is_installed_gateway(&gateway, &install));

        let other = tempfile::tempdir().unwrap();
        let foreign = other.path().join("mur-research-gateway");
        std::fs::write(&foreign, "").unwrap();
        assert!(!is_installed_gateway(&foreign, &install));
        assert!(!is_installed_gateway(&install.join("missing"), &install));

        // A gateway-named symlink to something else is judged by its target.
        #[cfg(unix)]
        {
            let real = install.join("addon");
            std::fs::write(&real, "").unwrap();
            let sub = other.path().join("sub");
            std::fs::create_dir(&sub).unwrap();
            let link = sub.join("mur-research-gateway");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(!is_installed_gateway(&link, &install));
        }
    }

    #[test]
    fn an_oversized_payload_is_refused_without_quoting_it() {
        let keys = HandedKeys::from([("keychain:mur/brave".into(), "k".repeat(MAX_PAYLOAD))]);
        let err = encode(&keys).unwrap_err().to_string();
        assert!(!err.contains("kkk"), "{err}");
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::io::Write;
        use std::os::fd::{AsRawFd, IntoRawFd};

        #[test]
        fn a_payload_survives_the_pipe_with_the_write_end_still_open() {
            let keys = HandedKeys::from([("keychain:mur/brave".into(), "bsa-1".into())]);
            let (r, mut w) = std::io::pipe().unwrap();
            w.write_all(encode(&keys).unwrap().as_bytes()).unwrap();
            let fd = std::os::fd::OwnedFd::from(r).into_raw_fd();
            assert_eq!(read_handed_fd(&fd.to_string()).unwrap(), keys);
        }

        #[test]
        fn junk_is_refused_without_quoting_it() {
            let (r, mut w) = std::io::pipe().unwrap();
            w.write_all(b"\"sekrit\"\n").unwrap();
            let fd = std::os::fd::OwnedFd::from(r).into_raw_fd();
            let err = read_handed_fd(&fd.to_string()).unwrap_err();
            assert!(!format!("{err:#}").contains("sekrit"), "{err:#}");
        }

        #[test]
        fn stdio_non_pipes_and_empty_pipes_are_refused() {
            for raw in ["0", "2", "-1", "x"] {
                assert!(read_handed_fd(raw).is_err(), "{raw}");
            }
            let file = tempfile::tempfile().unwrap();
            assert!(read_handed_fd(&file.as_raw_fd().to_string()).is_err());
            assert!(file.metadata().is_ok(), "a non-pipe fd must stay open");
            let (r, w) = std::io::pipe().unwrap();
            drop(w);
            let fd = std::os::fd::OwnedFd::from(r).into_raw_fd();
            assert!(read_handed_fd(&fd.to_string()).is_err());
        }
    }
}
