//! Daemon dispatch (#2116, #2081): the sealed half of the daemon handoff.
//!
//! A child spawned here holds one key, this agent's own: it may not read
//! `keys/`, and the stdin handoff carries nothing else. A run needs two
//! signers, the fleet's `router` for agent events and the control plane for
//! `System` ones. When this agent is not both (`runs_locally`), spawning
//! anyway is what produced runs of UNSIGNED channel events. So it writes one
//! signed request file and lets `mur-daemon` (outside every sandbox) launch
//! the run; the daemon's child reads keys from disk like a terminal run.

use std::path::Path;

use mur_track::daemon_heartbeat::{
    DAEMON_PROTOCOL, DaemonHeartbeat, DaemonState, MIN_DAEMON_PROTOCOL,
};
use mur_track::fleet_dispatch_request::{
    FLEET_DISPATCH_REQUEST_DIR, FLEET_RUN_LOG_FILE, FleetDispatch, FleetDispatchRequest,
};

use super::messages::needs_the_daemon_because;
use super::{FleetRunTool, ToolError, ToolOutput, dispatched_reply};

pub(super) fn dispatch_via_daemon(
    tool: &FleetRunTool,
    dispatch: FleetDispatch,
    router: &str,
    stale_timeout: bool,
) -> Result<ToolOutput, ToolError> {
    let fleet = dispatch.fleet.clone();
    let run_id = dispatch.run_id.clone();
    let cfg = mur_common::config::Config::load_or_default(&tool.mur_home.join("config.yaml"))
        .fleet_dispatch;

    // Without a key there is nothing the daemon could verify, and an
    // unverifiable request is one it must reject. Say so now, not later.
    let why = needs_the_daemon_because(&fleet, &tool.agent_name, router);
    let Some(identity) = tool.signing.as_ref() else {
        return Err(ToolError::Execution(format!(
            "{why}, so it has to be launched by the MUR daemon, and this agent has no signing \
             key to sign that request with. Run it from a terminal instead: mur fleet run {fleet}"
        )));
    };
    // A request nobody sweeps is a run that silently never starts, while the
    // caller holds a handle that claims "dispatched".
    let state = daemon_state(&tool.mur_home, cfg.heartbeat_stale_secs, chrono::Utc::now());
    if let Some(reason) = daemon_unavailable(&state) {
        return Err(ToolError::Execution(format!(
            "{why}, so the MUR daemon has to launch it, and {reason}"
        )));
    }

    let req =
        FleetDispatchRequest::create(dispatch, identity, tool.key_version, chrono::Utc::now());
    write_request(&tool.mur_home, &req)
        .map_err(|e| ToolError::Execution(format!("write fleet dispatch request: {e}")))?;

    let log_path =
        mur_common::paths::fleet_run_dir(&tool.mur_home, &fleet, &run_id).join(FLEET_RUN_LOG_FILE);
    let mut reply = dispatched_reply(&run_id, &fleet, &log_path, stale_timeout);
    reply["via"] = serde_json::json!("daemon");
    reply["signed_as"] = serde_json::json!(router);
    Ok(reply.to_string().into())
}

/// Atomically drop the request: tmp + rename, named by its (unique) run id.
pub(super) fn write_request(mur_home: &Path, req: &FleetDispatchRequest) -> anyhow::Result<()> {
    let dir = mur_home.join(FLEET_DISPATCH_REQUEST_DIR);
    std::fs::create_dir_all(&dir)?;
    let name = format!("{}.yaml", req.dispatch.run_id);
    let tmp = dir.join(format!(".{name}.tmp"));
    std::fs::write(&tmp, serde_yaml_ng::to_string(req)?)?;
    std::fs::rename(&tmp, dir.join(name))?;
    Ok(())
}

/// What the daemon's heartbeat says about a request dropped now (#2547). A
/// pid probe is not used: whether a sealed process may signal another is up
/// to the sandbox, the heartbeat is not.
///
/// Reads [`mur_common::paths::daemon_heartbeat_path`], not `murmurd.lock`:
/// the sandbox grants a read on the heartbeat DIRECTORY (Landlock pins a file
/// grant to one inode), and only a daemon that sweeps the request inbox
/// writes it. Its `protocol` says which dispatch rules that daemon applies.
pub(crate) fn daemon_state(
    mur_home: &Path,
    stale_secs: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> DaemonState {
    let body = std::fs::read_to_string(mur_common::paths::daemon_heartbeat_path(mur_home)).ok();
    DaemonHeartbeat::classify(body.as_deref(), stale_secs, now)
}

/// The closing clause of a refusal ("..., and {this}") for every state but
/// [`DaemonState::Serving`]. Each names the one remedy that works for it: a
/// second `mur daemon start` beside a live daemon exits on the singleton
/// lock, so a live-but-unfit daemon gets `mur daemon restart`.
pub(crate) fn daemon_unavailable(state: &DaemonState) -> Option<String> {
    Some(match state {
        DaemonState::Serving => return None,
        DaemonState::Absent => "the daemon is not running. Start it with `mur daemon start`, \
             then dispatch again."
            .to_string(),
        DaemonState::Stale { age_secs } => format!(
            "the daemon's last heartbeat is {age_secs}s old, so it is down or hung. Restart it \
             with `mur daemon restart`, then dispatch again."
        ),
        DaemonState::FutureDated { ahead_secs } => format!(
            "the daemon's heartbeat is dated {ahead_secs}s in the future, so it cannot show the \
             daemon is up. Check the system clock, restart it with `mur daemon restart`, then \
             dispatch again."
        ),
        DaemonState::TooOld { protocol } => format!(
            "the running daemon is older than this agent (dispatch protocol {}, this agent \
             needs {MIN_DAEMON_PROTOCOL} or later), so it would apply different dispatch rules. \
             Restart it onto the installed build with `mur daemon restart`, then dispatch again.",
            protocol.map_or_else(|| "unversioned".to_string(), |p| p.to_string())
        ),
        DaemonState::TooNew { protocol } => format!(
            "the running daemon speaks dispatch protocol {protocol}, newer than this agent \
             understands ({DAEMON_PROTOCOL}). Restart this agent onto the installed build, then \
             dispatch again."
        ),
        DaemonState::NotServing => "the daemon is running but not serving requests: it cannot \
             read ~/.mur/config.yaml, so nothing is launched. Fix the config (the daemon log \
             names the error); the daemon re-reads it on every pass. Then dispatch again."
            .to_string(),
    })
}
