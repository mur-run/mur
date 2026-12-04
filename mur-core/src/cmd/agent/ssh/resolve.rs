//! CLI-only lookups: a hostname to its host keys, a key comment to its
//! fingerprint. The runtime never does either (spec "Fingerprints only"); the
//! results are shown to the user and written only after confirmation.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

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
/// Upper bound for the override. `ssh-keyscan -T` parses into a C `int`, so a
/// huge value would make the scan itself fail; anything above this is clamped.
pub const MAX_KEYSCAN_TIMEOUT: Duration = Duration::from_secs(3600);
/// Total budget for the reachability probe after a failed scan — DNS lookup
/// and every connect attempt together.
pub const PORT_PROBE_BUDGET: Duration = Duration::from_secs(5);

/// The keyscan timeout from an env value: a positive integer of seconds
/// (clamped to [`MAX_KEYSCAN_TIMEOUT`]), or the default for anything else
/// (unset, zero, negative, garbage).
pub fn keyscan_timeout_from(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .map(|s| Duration::from_secs(s).min(MAX_KEYSCAN_TIMEOUT))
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
        let stderr = String::from_utf8_lossy(&out.stderr);
        let status = (!out.status.success()).then(|| out.status.to_string());
        bail!(
            "{}",
            empty_scan_message(host, port, timeout, status.as_deref(), &stderr, || {
                port_open_within(
                    host,
                    port,
                    PORT_PROBE_BUDGET,
                    resolve_addrs,
                    TcpStream::connect_timeout,
                )
            })
        );
    }
    Ok(keys)
}

/// The error for a scan that returned no keys. `failed_status` is the exit
/// status when the scanner exited non-zero. The TCP probe runs first and
/// decides the wording: an unreachable port also makes `ssh-keyscan` exit
/// non-zero with stderr (e.g. "Broken pipe"), so a non-zero exit alone does
/// not mean the scanner itself failed. Stderr wording varies across OpenSSH
/// builds and is never matched on; it is only carried as a note.
pub fn empty_scan_message(
    host: &str,
    port: u16,
    timeout: Duration,
    failed_status: Option<&str>,
    stderr: &str,
    probe: impl FnOnce() -> bool,
) -> String {
    let stderr = stderr.trim();
    let open = probe();
    match failed_status {
        Some(status) if open && !stderr.is_empty() => {
            format!("{KEYSCAN_BIN} failed for {host}:{port} ({status}): {stderr}")
        }
        _ if !open && !stderr.is_empty() => format!(
            "{} [{KEYSCAN_BIN} said: {stderr}]",
            no_keys_message(host, port, timeout, false)
        ),
        _ => no_keys_message(host, port, timeout, open),
    }
}

/// System resolver, as a pluggable function for [`port_open_within`].
fn resolve_addrs(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    (host, port).to_socket_addrs().map(Iterator::collect)
}

/// Whether a plain TCP connect to `host:port` succeeds within `budget`, DNS
/// included. The lookup runs on a helper thread so a hanging resolver cannot
/// outlast the budget; connects share whatever time is left. `resolve` and
/// `connect` are injectable for tests.
pub fn port_open_within<R, C, S>(
    host: &str,
    port: u16,
    budget: Duration,
    resolve: R,
    connect: C,
) -> bool
where
    R: FnOnce(&str, u16) -> std::io::Result<Vec<SocketAddr>> + Send + 'static,
    C: Fn(&SocketAddr, Duration) -> std::io::Result<S>,
{
    let deadline = Instant::now() + budget;
    let (tx, rx) = mpsc::channel();
    let owned = host.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(resolve(&owned, port));
    });
    let Ok(Ok(addrs)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
        return false;
    };
    for addr in addrs {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        if connect(&addr, left).is_ok() {
            return true;
        }
    }
    false
}

/// The error for a scan that returned no keys. States only what was observed;
/// the cause is offered as a likely one, not a diagnosis.
pub fn no_keys_message(host: &str, port: u16, timeout: Duration, port_open: bool) -> String {
    let secs = timeout.as_secs();
    if port_open {
        let longer = (secs.saturating_mul(2)).min(MAX_KEYSCAN_TIMEOUT.as_secs());
        let retry = if longer > secs {
            format!(" Retry with a longer timeout, e.g. {KEYSCAN_TIMEOUT_ENV}={longer}.")
        } else {
            String::new()
        };
        format!(
            "{KEYSCAN_BIN} returned no host keys for {host}:{port} within {secs}s, although a \
             TCP connection to the port succeeded. A likely cause is an SSH server slow to send \
             its banner (for example reverse DNS on the client; `UseDNS no` in sshd_config may \
             help).{retry}"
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
