//! CLI-only lookups: a hostname to its host keys, a key comment to its
//! fingerprint. The runtime never does either (spec "Fingerprints only"); the
//! results are shown to the user and written only after confirmation.

use std::net::{TcpStream, ToSocketAddrs};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use mur_common::agent::{SshKnownHost, fingerprint_of_base64, is_fingerprint};

/// Host-key scanner. Ships with OpenSSH on macOS and every Linux distro.
pub const KEYSCAN_BIN: &str = "ssh-keyscan";
pub use mur_ssh_request::SSH_ADD_BIN;
/// Default per-host timeout handed to `ssh-keyscan -T`. Generous on purpose:
/// a server doing reverse-DNS on the client (`UseDNS yes`) can take ~10s to
/// send its banner, and a scan that gives up then blocks the approval (#2720).
pub const DEFAULT_KEYSCAN_TIMEOUT: Duration = Duration::from_secs(30);
/// Env var overriding [`DEFAULT_KEYSCAN_TIMEOUT`], in whole seconds.
pub const KEYSCAN_TIMEOUT_ENV: &str = "MUR_SSH_KEYSCAN_TIMEOUT";
/// How long the reachability probe after a failed scan may take.
const PORT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The keyscan timeout from an env value: a positive integer of seconds, or
/// the default for anything else (unset, zero, negative, garbage).
pub fn keyscan_timeout_from(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_KEYSCAN_TIMEOUT)
}

/// The keyscan timeout in effect, honouring [`KEYSCAN_TIMEOUT_ENV`].
pub fn keyscan_timeout() -> Duration {
    keyscan_timeout_from(std::env::var(KEYSCAN_TIMEOUT_ENV).ok().as_deref())
}

/// One host key a scan returned, with its fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub struct ScannedKey {
    pub fingerprint: String,
    pub entry: SshKnownHost,
}

/// Reject anything that is not a DNS name or an address. The same rule the
/// `ssh_request` reader applies (`mur_ssh_request`), so a host
/// the CLI accepts is one a request could name.
pub fn validate_host(host: &str) -> Result<()> {
    mur_ssh_request::RequestHost::parse(host, None)
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Scan `host:port` once and return every host key it offers.
pub fn scan_host(host: &str, port: u16) -> Result<Vec<ScannedKey>> {
    validate_host(host)?;
    let timeout = keyscan_timeout();
    let out = Command::new(KEYSCAN_BIN)
        .arg("-T")
        .arg(timeout.as_secs().to_string())
        .arg("-p")
        .arg(port.to_string())
        .arg(host)
        .output()
        .with_context(|| format!("run {KEYSCAN_BIN}"))?;
    let keys = parse_keyscan(&String::from_utf8_lossy(&out.stdout));
    if keys.is_empty() {
        bail!(
            "{}",
            no_keys_message(host, port, timeout, port_open(host, port))
        );
    }
    Ok(keys)
}

/// Whether a plain TCP connect to `host:port` succeeds — tells a slow SSH
/// server apart from an unreachable one after an empty scan.
fn port_open(host: &str, port: u16) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|a| TcpStream::connect_timeout(&a, PORT_PROBE_TIMEOUT).is_ok())
}

/// The error for a scan that returned no keys. An open port means the server
/// answered TCP but not SSH within the timeout, so point at the knob.
pub fn no_keys_message(host: &str, port: u16, timeout: Duration, port_open: bool) -> String {
    let secs = timeout.as_secs();
    if port_open {
        format!(
            "{KEYSCAN_BIN} returned no host keys for {host}:{port} within {secs}s, but the port \
             is open — the SSH server is slow to send its banner (often reverse DNS; \
             `UseDNS no` in sshd_config fixes it). Retry with a longer timeout, e.g. \
             {KEYSCAN_TIMEOUT_ENV}=60"
        )
    } else {
        format!(
            "{KEYSCAN_BIN} returned no host keys for {host}:{port} within {secs}s — is the host \
             reachable? (or pass --host-key <fingerprint> you obtained out of band)"
        )
    }
}

/// `ssh-keyscan` stdout → keys. Comment lines and anything malformed are
/// skipped; duplicates (same fingerprint) are kept once.
pub fn parse_keyscan(stdout: &str) -> Vec<ScannedKey> {
    let mut keys: Vec<ScannedKey> = Vec::new();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut f = line.split_whitespace();
        let (Some(host), Some(key_type), Some(b64)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let Some(fingerprint) = fingerprint_of_base64(b64) else {
            continue;
        };
        if keys.iter().any(|k| k.fingerprint == fingerprint) {
            continue;
        }
        keys.push(ScannedKey {
            fingerprint,
            entry: SshKnownHost {
                host: host.to_string(),
                key_type: key_type.to_string(),
                key_base64: b64.to_string(),
            },
        });
    }
    keys
}

/// A `--key` value: a fingerprint as given, or a comment resolved to one.
#[derive(Debug, Clone, PartialEq)]
pub enum KeyRef {
    Fingerprint(String),
    /// Looked up in the user's ssh-agent; the comment is never written.
    Resolved {
        fingerprint: String,
        comment: String,
    },
}

impl KeyRef {
    pub fn fingerprint(&self) -> &str {
        match self {
            Self::Fingerprint(fp)
            | Self::Resolved {
                fingerprint: fp, ..
            } => fp,
        }
    }
}

/// Resolve `--key`. A fingerprint is taken as is; anything else must match
/// exactly one key comment in `ssh-add -L`.
pub fn resolve_key(arg: &str) -> Result<KeyRef> {
    if is_fingerprint(arg) {
        return Ok(KeyRef::Fingerprint(arg.to_string()));
    }
    if arg.starts_with(mur_common::agent::FINGERPRINT_PREFIX) {
        bail!("'{arg}' looks like a fingerprint but is malformed (expected SHA256: + 43 chars)");
    }
    let out = Command::new(SSH_ADD_BIN)
        .arg("-L")
        .output()
        .with_context(|| format!("run {SSH_ADD_BIN} -L"))?;
    let listed = String::from_utf8_lossy(&out.stdout);
    match_comment(&listed, arg)
}

/// `ssh-add -L` stdout → the single key whose comment is exactly `comment`.
pub fn match_comment(listed: &str, comment: &str) -> Result<KeyRef> {
    let hits: Vec<String> = listed
        .lines()
        .filter_map(|l| {
            let mut f = l.splitn(3, ' ');
            let (_ty, b64, c) = (f.next()?, f.next()?, f.next().unwrap_or("").trim());
            (c == comment).then(|| fingerprint_of_base64(b64)).flatten()
        })
        .collect();
    match hits.as_slice() {
        [fp] => Ok(KeyRef::Resolved {
            fingerprint: fp.clone(),
            comment: comment.to_string(),
        }),
        [] => bail!(
            "no key in your ssh-agent has the comment '{comment}' \
             (`{SSH_ADD_BIN} -l` lists them; or pass the SHA256: fingerprint)"
        ),
        many => bail!(
            "{} keys in your ssh-agent share the comment '{comment}'; pass the fingerprint instead:\n  {}",
            many.len(),
            many.join("\n  ")
        ),
    }
}

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod tests;
