//! Shared A2A dial helper — issues a JSON-RPC request to a local agent,
//! either via its running Unix socket or by spawning the runtime
//! ephemerally in stdio mode.
//!
//! Consumed by:
//!   - `cmd/agent/comm.rs` for `mur agent card` / `mur agent send`
//!   - `cmd/skill_install.rs` for `mur skill install agent://...`

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use mur_common::LockFile;
use serde_json::{Value, json};

use crate::cmd::agent::{attest::verify_runtime_at, resolve_runtime_target};

/// Strategy for reaching the target agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum DialMode {
    /// Use the running agent's socket if available, otherwise spawn an
    /// ephemeral runtime in stdio mode. Default for CLI use.
    Auto,
    /// Require the target agent to be running. Fail otherwise. Used by
    /// flows that must not pay the cold-start cost (or where ephemeral
    /// spawn would mask a misconfiguration).
    RequireRunning,
    /// Always spawn an ephemeral runtime. Useful for tests and for
    /// pulling skills from agents that the user explicitly does not want
    /// to keep resident.
    ForceEphemeral,
}

mod idle;
#[cfg(test)]
use idle::{HEARTBEAT_DIAL_IO_TIMEOUT, LEGACY_DIAL_IO_TIMEOUT};
use idle::{
    dial_io_timeout_for, is_io_timeout, is_peer_gone, note_frame, target_exited, timeout_error,
};

mod step;
pub use step::*;
mod stream;
pub use stream::*;

pub use mur_common::agent_name::{NameMatch, agent_dir_names, match_agent_name};

/// Resolve a user-typed agent name to the canonical on-disk agent name,
/// matching case-insensitively. CLI users shouldn't have to remember the
/// exact casing (`mur agent send mur` should work as well as `... Mur`).
///
/// The runtime's spoof check ([`mur-agent-runtime`] `verify_name_match`)
/// requires the name passed downstream to equal the profile's `name` field,
/// which for every MUR-created agent equals its directory name — so we
/// return the real directory name.
///
/// The answer always comes from the directory listing, never from probing
/// `agents/<typed>/profile.yaml`: on a case-insensitive filesystem (the macOS
/// default) that probe succeeds for any casing and would hand the typed
/// spelling straight back (#2208). An entry spelled exactly like `typed`
/// wins; otherwise a single case-insensitive match is returned. No match, or
/// several case variants with none exact (only possible on a case-sensitive
/// filesystem), returns the input unchanged so downstream code emits its
/// normal "not found / not running" error.
pub fn canonicalize_agent_name(home: &Path, typed: &str) -> String {
    match match_agent_name(&agent_dir_names(home), typed) {
        NameMatch::Found(name) => name,
        NameMatch::Missing | NameMatch::Ambiguous(_) => typed.to_string(),
    }
}

/// Dial the named agent and return the `result` field of the JSON-RPC
/// response. Errors carry the agent name and method for diagnosability.
///
/// `request_id` is auto-generated; the helper enforces id matching so
/// callers can't accidentally race their own requests.
pub fn dial_method(
    home: &Path,
    agent_name: &str,
    method: &str,
    params: Value,
    mode: DialMode,
) -> Result<Value> {
    dial_method_inner(home, agent_name, method, params, mode, None)
}

/// Send an approval answer (`mur_common::owner_call::ANSWER_METHODS`) to a
/// running agent, signed as the owner's. Every surface that answers goes
/// through here, and only for an answer it is itself giving: [`dial_method`]
/// sends the same methods unsigned, because callers forward to it whatever a
/// paired phone asked for.
///
/// Signing is bound to the on-disk spelling of the agent's name. A token that
/// cannot be read is not fatal: the answer goes out bare and the runtime's
/// refusal names the cause.
pub fn dial_answer(
    home: &Path,
    agent_name: &str,
    method: &str,
    mut params: Value,
) -> Result<Value> {
    let agent = canonicalize_agent_name(home, agent_name);
    match mur_common::owner_call::attach_answer(&mut params, home, &agent, method) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => return Err(e.into()),
        Err(e) => {
            tracing::warn!(error = %e, "could not read the approval token; answering without proof")
        }
    }
    dial_method(home, &agent, method, params, DialMode::RequireRunning)
}

fn dial_method_inner(
    home: &Path,
    agent_name: &str,
    method: &str,
    params: Value,
    mode: DialMode,
    deadline: Option<Instant>,
) -> Result<Value> {
    // Case-insensitive name resolution: `mur agent send mur` works the same as
    // `... Mur`. Returns the canonical (on-disk) name so the runtime's
    // exact-match spoof check still passes downstream.
    let canonical = canonicalize_agent_name(home, agent_name);
    let agent_name = canonical.as_str();
    let _span = tracing::info_span!("a2a.dial", agent = %agent_name, method = %method).entered();
    tracing::debug!(?mode, "dialing");

    // Owner methods carry proof that the caller is the user (#2488). Bound to
    // this agent, method and params, stamped, and single-use (#2498), so the
    // socket it lands on can neither re-aim nor repeat it. Attached last: the
    // params are final here. A token that cannot be read is not fatal: the
    // runtime's refusal names the cause.
    let mut params = params;
    if let Err(e) = mur_common::owner_call::attach(&mut params, home, agent_name, method) {
        tracing::warn!(error = %e, "could not read the approval token; sending without owner proof");
    }

    let request_id = json!(1);
    let request = json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": method,
        "params": params,
    });

    let lock_path = home.join("agents").join(agent_name).join("running.lock");
    let is_running = lock_path.exists();

    // Pre-flight version gate: refuse a versioned method against a running peer
    // whose advertised proto is too low — with an actionable error, not -32601.
    // Reads the peer's running.lock (cheap, local). Ungated methods (min 0) skip.
    if is_running {
        let needed = mur_common::build::method_min_proto(method);
        if needed > 0
            && let Ok(bytes) = fs::read(&lock_path)
            && let Ok(lock) = serde_json::from_slice::<LockFile>(&bytes)
            && lock.proto_version < needed
        {
            let sha = if lock.build_sha.is_empty() {
                "unknown"
            } else {
                &lock.build_sha
            };
            bail!(
                "agent '{agent_name}' is running a stale runtime (proto {}, build {}); \
                 the requested capability '{method}' needs proto {needed}. \
                 Run 'mur agent restart {agent_name}' to apply the installed runtime.",
                lock.proto_version,
                sha
            );
        }
    }

    match (mode, is_running) {
        (DialMode::RequireRunning, false) => bail!(
            "agent '{agent_name}' is not running (no {})",
            lock_path.display()
        ),
        (DialMode::ForceEphemeral, _) => dial_ephemeral(home, agent_name, &request, &request_id),
        (_, true) => dial_socket(&lock_path, agent_name, &request, &request_id, deadline),
        (_, false) => match dial_ephemeral(home, agent_name, &request, &request_id) {
            Ok(v) => Ok(v),
            // Race: another runtime (e.g. the Hub's auto-start) came up between
            // our lock check and the spawn, so the ephemeral child refused with
            // "already running". The agent IS up — wait for it to publish its
            // running.lock, then dial its socket instead of failing.
            Err(e) if e.to_string().contains("already running") => {
                for _ in 0..20 {
                    if lock_path.exists() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                if lock_path.exists() {
                    dial_socket(&lock_path, agent_name, &request, &request_id, deadline)
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        },
    }
}

fn dial_socket(
    lock_path: &Path,
    agent_name: &str,
    request: &Value,
    request_id: &Value,
    deadline: Option<Instant>,
) -> Result<Value> {
    let bytes = fs::read(lock_path).with_context(|| format!("read {}", lock_path.display()))?;
    let lock: LockFile = serde_json::from_slice(&bytes).context("parse running.lock")?;
    let proto = lock.proto_version;
    let sock = lock.transports.unix_socket.ok_or_else(|| {
        anyhow!(
            "agent '{agent_name}' has no unix-socket transport (TCP-only transports are not yet supported by the install path)"
        )
    })?;

    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        let idle = dial_io_timeout_for(proto);
        let timeout = deadline::bounded(idle, deadline)
            .ok_or_else(|| deadline::passed(agent_name, request))?;
        let stream = std::os::unix::net::UnixStream::connect(&sock)
            .with_context(|| format!("connect {sock}"))?;
        // Bound both directions: without these, a stalled or crashed peer
        // (or one silently waiting on a HITL prompt) blocks `mur agent send`
        // forever with no feedback (dogfood issue: hung for 5+ minutes).
        // `Bounded` re-arms the timeout before every socket call, so an idle
        // silence and the deadline are both enforced per read, never per frame.
        let mut writer = deadline::Bounded {
            stream: stream.try_clone()?,
            idle,
            deadline,
        };
        let line = format!("{}\n", serde_json::to_string(request)?);
        writer.write_all(line.as_bytes()).map_err(|e| {
            if is_io_timeout(&e) && writer.expired() {
                deadline::passed(agent_name, request)
            } else if is_io_timeout(&e) {
                anyhow!(
                    "agent '{agent_name}' did not accept the request within {}s (write timed out); \
                     check `mur agent logs {agent_name}`",
                    timeout.as_secs()
                )
            } else {
                anyhow!(e).context("write request")
            }
        })?;
        writer.flush().context("flush request")?;
        let reader = BufReader::new(deadline::Bounded {
            stream,
            idle,
            deadline,
        });
        let mut last_frame: Option<(String, String)> = None;
        for line in reader.lines() {
            let line = line.map_err(|e| {
                if is_io_timeout(&e) && writer.expired() {
                    deadline::passed(agent_name, request)
                } else if is_io_timeout(&e) {
                    timeout_error(
                        agent_name,
                        proto,
                        timeout,
                        last_frame.as_ref(),
                        "did not respond within",
                    )
                } else if is_peer_gone(&e) {
                    target_exited(agent_name)
                } else {
                    anyhow!(e).context("read response line")
                }
            })?;
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                note_frame(&mut last_frame, &v);
                if v.get("id") == Some(request_id) {
                    if let Some(err) = v.get("error") {
                        bail!("agent '{agent_name}' returned error: {err}");
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
            }
            // Every non-answer frame, malformed ones included, checks the
            // deadline: lines already buffered never reach the socket, so
            // `Bounded` alone cannot stop a burst of them.
            if writer.expired() {
                return Err(deadline::passed(agent_name, request));
            }
        }
        Err(target_exited(agent_name))
    }
    #[cfg(not(unix))]
    {
        let _ = sock;
        bail!("unix socket transport is only supported on unix hosts")
    }
}

fn dial_ephemeral(
    home: &Path,
    agent_name: &str,
    request: &Value,
    request_id: &Value,
) -> Result<Value> {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let runtime = resolve_runtime_target();
    if !runtime.is_absolute() && !runtime.exists() {
        bail!(
            "agent '{agent_name}' not running and runtime binary not found at {} (set MUR_AGENT_RUNTIME_BIN)",
            runtime.display()
        );
    }
    verify_runtime_at(&runtime).with_context(|| {
        format!("cannot reach agent '{agent_name}' — runtime attestation failed")
    })?;

    let mut child = std::process::Command::new(&runtime)
        .env("MUR_HOME", home)
        .args(["--profile", agent_name])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {}", runtime.display()))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("no stdin on spawned runtime"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("no stdout on spawned runtime"))?;
    // Drain stderr on a thread so a failed startup (invalid profile.id,
    // name mismatch, etc.) is surfaced instead of swallowed (H2). Reading on
    // a thread also avoids a pipe-buffer deadlock if the runtime is chatty.
    let stderr_thread = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = String::new();
            let _ = err.read_to_string(&mut buf);
            buf
        })
    });

    let req_line = format!("{}\n", serde_json::to_string(request)?);
    stdin
        .write_all(req_line.as_bytes())
        .context("write to runtime stdin")?;
    drop(stdin);

    let reader = BufReader::new(stdout);
    let mut found: Option<Value> = None;
    let mut last_err: Option<Value> = None;
    for line in reader.lines() {
        let line = line.context("read runtime stdout")?;
        let v: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if v.get("id") == Some(request_id) {
            if let Some(err) = v.get("error") {
                last_err = Some(err.clone());
                break;
            }
            found = Some(v.get("result").cloned().unwrap_or(Value::Null));
            break;
        }
    }

    // Best-effort SIGTERM. The ephemeral runtime will also exit when its
    // stdin closes, but we don't want to wait indefinitely.
    #[cfg(unix)]
    {
        let pid = child.id();
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    let _ = child.wait();

    if let Some(err) = last_err {
        bail!("agent '{agent_name}' returned error: {err}");
    }
    if let Some(result) = found {
        return Ok(result);
    }

    // No JSON-RPC result. Surface the runtime's stderr tail so startup
    // failures (invalid profile.id, name mismatch, sandbox errors) aren't
    // swallowed behind a generic message (H2).
    let stderr = stderr_thread
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let tail: Vec<&str> = stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(8)
        .collect();
    if tail.is_empty() {
        bail!("ephemeral runtime did not produce a response for '{agent_name}'");
    }
    let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    bail!("ephemeral runtime for '{agent_name}' exited before responding:\n{tail}");
}

mod deadline;
pub use deadline::dial_method_until;
mod park_reason;
pub use park_reason::ParkReason;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[cfg(unix)]
mod timeout_tests;

#[cfg(test)]
mod step_parse_tests;
