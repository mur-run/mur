//! Sweep `~/.mur/inbox/fleet-dispatch-requests/` (#2116): launch fleets that
//! a sealed agent asked for but could not sign.
//!
//! A sealed agent's child holds only that agent's key (the seal denies
//! `keys/`, and the stdin handoff carries nothing else). A run is signed by
//! the fleet's router and, for its `System` events, by the control plane; an
//! agent that is not both (`fleet_run::runs_locally`) drops a signed request
//! instead (#2116 for the router, #2081 for the control plane). This process
//! runs outside every sandbox: its child reads `keys/` from disk exactly like
//! a terminal `mur fleet run`, so every event is signed by the identity it
//! names and no agent ever holds another agent's key.
//!
//! The request file is attacker-writable, so nothing in it is trusted until
//! the signature verifies against the requester's on-disk pubkey, and then
//! every gate the runtime applied is applied AGAIN here from the user's own
//! config: the request can only ask, never authorize.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Context;
use mur_common::config::Config;
use mur_common::identity::AgentIdentity;
use mur_track::daemon_heartbeat::DaemonHeartbeat;
use mur_track::fleet_dispatch_request::{
    FLEET_DISPATCH_RECORD_FILE, FLEET_DISPATCH_REQUEST_DIR, FLEET_RUN_LOG_FILE as RUN_LOG_FILE,
    FleetDispatchRecord, FleetDispatchRequest, FleetDispatchStatus,
};

pub fn spawn(mur_dir: PathBuf) {
    tokio::spawn(async move {
        let dir = mur_dir.join(FLEET_DISPATCH_REQUEST_DIR);
        // The last pass that could read the config and so swept (#2547).
        let mut last_sweep_ok_at = None;
        let mut warned_poll: Option<String> = None;
        loop {
            // Re-read every pass: the allowlist is the user's to change at
            // any time, and a revoked fleet must stop launching immediately.
            let cfg = Config::try_load(&mur_dir.join("config.yaml"));
            let dispatch_cfg = cfg
                .as_ref()
                .map(|c| c.fleet_dispatch.clone())
                .unwrap_or_default();
            let warning = dispatch_cfg.poll_secs_warning();
            if warning.is_some() && warning != warned_poll {
                tracing::warn!("fleet-dispatch: {}", warning.as_deref().unwrap_or_default());
            }
            warned_poll = warning;
            let now = chrono::Utc::now();
            if cfg.is_ok() {
                last_sweep_ok_at = Some(now);
            }
            // Beat BEFORE sweeping, and on EVERY pass: an agent checks this
            // to know a request will be served, a sweep that errors is still
            // a live sweeper, and an unreadable config must read as "up, not
            // serving" rather than "down".
            if let Err(e) = write_heartbeat(&mur_dir, now, last_sweep_ok_at) {
                tracing::warn!(error = %e, "fleet-dispatch: heartbeat write failed");
            }
            match &cfg {
                Ok(cfg) => {
                    if let Err(e) = sweep(&mur_dir, &dir, cfg, &mur_bin()) {
                        tracing::warn!(error = %e, "fleet-dispatch sweep failed");
                    }
                }
                // Unreadable config = no allowlist = nothing may launch. The
                // requests stay queued and expire on their freshness window.
                Err(e) => {
                    tracing::warn!(error = %e, "fleet-dispatch: config unreadable; not sweeping")
                }
            }
            let period = dispatch_cfg.effective_poll_secs();
            tokio::time::sleep(std::time::Duration::from_secs(period)).await;
        }
    });
}

/// Stamp the agent-readable heartbeat ([`mur_common::paths::daemon_heartbeat_path`]).
///
/// Written here, by the sweeper, and not by the lock-file loop: its meaning is
/// "requests in the inbox are being served", which only this loop can promise.
/// It carries this build's [`mur_track::daemon_heartbeat::DAEMON_PROTOCOL`] so
/// a runtime can tell a daemon too old for its dispatch rules from a current
/// one, and `last_sweep_ok_at` so it can tell "up, not serving" from "down".
/// tmp + rename inside the granted directory, so a sealed reader always sees a
/// whole file and the directory grant keeps covering the replaced inode.
pub fn write_heartbeat(
    mur_dir: &Path,
    now: chrono::DateTime<chrono::Utc>,
    last_sweep_ok_at: Option<chrono::DateTime<chrono::Utc>>,
) -> anyhow::Result<()> {
    let path = mur_common::paths::daemon_heartbeat_path(mur_dir);
    let dir = path.parent().context("heartbeat path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp", mur_common::paths::DAEMON_HEARTBEAT_FILE));
    let beat = DaemonHeartbeat::current(std::process::id(), now, last_sweep_ok_at);
    std::fs::write(&tmp, serde_json::to_vec(&beat)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The `mur` CLI to launch: `MUR_BIN` if set, else the `mur` beside this
/// binary (they ship together), else a PATH lookup as the last resort.
pub(crate) fn mur_bin() -> PathBuf {
    if let Some(v) = std::env::var_os("MUR_BIN") {
        return PathBuf::from(v);
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("mur")))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("mur"))
}

/// Same charset agent directories use; anything else is a traversal attempt.
fn valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// One pass over the request inbox. `pub` for the #2139 end-to-end test.
pub fn sweep(mur_dir: &Path, dir: &Path, cfg: &Config, mur_bin: &Path) -> anyhow::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    // One progress slot per fleet: two requests for the same fleet in one
    // pass would both see it idle, because the first child has not yet
    // written its progress file.
    let mut launched: HashSet<String> = HashSet::new();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "yaml"))
        .collect();
    paths.sort();
    for path in paths {
        // Single-shot either way: a rejected request must not be retried
        // forever, and a launched one is done.
        let verdict = process_one(mur_dir, &path, cfg, mur_bin, &mut launched);
        let _ = std::fs::remove_file(&path);
        if let Err(e) = verdict {
            tracing::warn!(request = %path.display(), error = %format!("{e:#}"), "fleet dispatch request rejected");
        }
    }
    Ok(())
}

fn process_one(
    mur_dir: &Path,
    path: &Path,
    cfg: &Config,
    mur_bin: &Path,
    launched: &mut HashSet<String>,
) -> anyhow::Result<()> {
    let req: FleetDispatchRequest =
        serde_yaml_ng::from_str(&std::fs::read_to_string(path).context("read request")?)
            .context("parse request")?;
    let d = &req.dispatch;
    // Shape gates first: these strings become path segments below.
    anyhow::ensure!(valid_agent_name(&d.requested_by), "invalid agent name");
    anyhow::ensure!(
        mur_common::fleet::valid_fleet_name(&d.fleet),
        "invalid fleet name"
    );
    anyhow::ensure!(
        mur_core::run_status::valid_run_id(&d.run_id)
            && d.run_id.starts_with(&format!("fleet-{}-", d.fleet)),
        "invalid run id"
    );
    anyhow::ensure!(
        req.is_fresh(chrono::Utc::now(), cfg.fleet_dispatch.request_max_age_secs),
        "outside freshness window"
    );
    // Trust anchor: the identity in the requester's own home, which no other
    // agent can write. From here on `requested_by` is a verified fact.
    let identity = AgentIdentity::load(&mur_dir.join("agents").join(&d.requested_by))
        .map_err(|e| anyhow::anyhow!("load agent identity: {e}"))?;
    anyhow::ensure!(
        req.verify(&identity.verifying_key_bytes()),
        "signature verification failed"
    );

    // The fleet's own tree (#2316); `d.fleet` and `d.run_id` were both
    // checked to be single path segments above.
    let run_dir = mur_common::paths::fleet_run_dir(mur_dir, &d.fleet, &d.run_id);
    let record_path = run_dir.join(FLEET_DISPATCH_RECORD_FILE);
    // A record means this run id was already decided: a replayed request.
    // Checked before writing anything, so a replay cannot overwrite the
    // original verdict either.
    anyhow::ensure!(!record_path.exists(), "run id already used (replay)");

    match authorize_and_launch(mur_dir, &req, cfg, mur_bin, &run_dir, launched) {
        Ok((router, pid)) => {
            write_record(
                &record_path,
                &req,
                Some(router),
                FleetDispatchStatus::Launched,
                None,
                Some(pid),
            )?;
            tracing::info!(fleet = %d.fleet, run_id = %d.run_id, dispatched_by = %d.requested_by, "fleet dispatched by daemon");
            Ok(())
        }
        Err(e) => {
            // Verified requester: leave the reason where its run handle points,
            // so `mur_job_status <run_id>` does not just stay silent.
            let _ = write_record(
                &record_path,
                &req,
                None,
                FleetDispatchStatus::Rejected,
                Some(format!("{e:#}")),
                None,
            );
            Err(e)
        }
    }
}

/// Re-apply every gate `fleet_run` applies, from the user's config — then
/// launch. Returns the router the child will sign as, and the child's pid.
fn authorize_and_launch(
    mur_dir: &Path,
    req: &FleetDispatchRequest,
    cfg: &Config,
    mur_bin: &Path,
    run_dir: &Path,
    launched: &mut HashSet<String>,
) -> anyhow::Result<(String, u32)> {
    let d = &req.dispatch;
    anyhow::ensure!(
        mur_agent_runtime::tools::fleet_run::allowed(&cfg.fleet_run, &d.requested_by, &d.fleet),
        "agent '{}' may not run fleet '{}' (fleet_run.agents / fleet_run.fleets)",
        d.requested_by,
        d.fleet
    );
    if let Some(dir) = &d.cwd {
        anyhow::ensure!(Path::new(dir).is_absolute(), "cwd must be absolute");
    }
    let fleet = mur_core::cmd::fleet::store::load_fleet(mur_dir, &d.fleet)?;
    // One listing for both identity checks, as in the runtime.
    let agent_names = mur_common::agent_name::agent_dir_names(mur_dir);
    anyhow::ensure!(
        !mur_agent_runtime::tools::fleet_run::lists_requester_among(
            &agent_names,
            &fleet.members,
            &d.requested_by
        ),
        "fleet '{}' lists the requesting agent '{}' as a member (self-delegation)",
        d.fleet,
        d.requested_by
    );
    let router = fleet.router_or_concierge().to_string();
    // A run the requester's own child can sign in full uses the runtime's
    // local handoff and has no business here. Decided by the same predicate
    // the runtime uses, so the two sides cannot disagree about a run.
    anyhow::ensure!(
        !mur_agent_runtime::tools::fleet_run::runs_locally_among(
            &agent_names,
            &d.requested_by,
            &router
        ),
        "fleet '{}' is routed by the requester itself; dispatch it locally",
        d.fleet
    );
    // The run itself never writes in `cwd`; members do, each inside its own
    // sandbox. What it does run there is `git rev-parse`, to name the
    // directory members are routed to and granted, and that runs no hook.
    // A one-shot Tier 1 run is the exception: it runs `git status` and `git
    // worktree add` in the repository `cwd` names, and both execute what that
    // repository's config and hooks say. Spawned by the requester, that stayed
    // inside the requester's sandbox. Here it would not, in a directory a
    // sandboxed agent chose, so it stays a terminal-only run. (`--worktree`
    // cannot ride in on the job text: `dispatch_argv` puts it after `--`.)
    //
    // This check is the message, not the boundary: it reads this process's
    // environment and this moment's `fleet.yaml`. The boundary is the flag
    // pinned on the child below.
    anyhow::ensure!(
        !(mur_agent_runtime::tools::fleet_run::runs_once(d.goal.as_deref(), d.job.as_deref())
            && mur_core::cmd::fleet::run::takes_worktree_path(&fleet, false)),
        "fleet '{}' would create per-track git worktrees itself, outside the sandbox of the \
         agent that asked; run it from a terminal: mur fleet run {} \"<job>\" --worktree",
        d.fleet,
        d.fleet
    );
    anyhow::ensure!(
        !launched.contains(&d.fleet),
        "a {} run was launched earlier in this sweep",
        d.fleet
    );
    if let Some(active) = mur_agent_runtime::tools::fleet_run::live_run_id(mur_dir, &d.fleet) {
        anyhow::bail!("a {} run is already live: run_id {active}", d.fleet);
    }

    let args = mur_agent_runtime::tools::fleet_run::dispatch_argv(
        &d.fleet,
        d.goal.as_deref(),
        d.job.as_deref(),
        &d.run_id,
        d.cwd.as_deref().map(Path::new),
        d.cwd_inferred,
    );
    std::fs::create_dir_all(run_dir).context("create run dir")?;
    let log = std::fs::File::create(run_dir.join(RUN_LOG_FILE)).context("create run log")?;
    let log_err = log.try_clone()?;
    // No signing handoff: this process is unsealed, so the child loads the
    // router's key from disk — the whole point of launching it here.
    //
    // Tier 1 is pinned off in the child, not inherited. The child decides for
    // itself whether to create worktrees, from its own environment (after
    // `mur` loads `~/.mur/.env`, which this daemon never reads) and from its
    // own read of `fleet.yaml`, so the refusal above cannot speak for it. An
    // explicit value is what `.env` loading leaves alone.
    let mut child = std::process::Command::new(mur_bin)
        .args(&args)
        .env(
            mur_core::cmd::fleet::run::EXEC_FLAG_ENV,
            mur_core::cmd::fleet::run::EXEC_FLAG_OFF,
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log))
        .stderr(std::process::Stdio::from(log_err))
        .spawn()
        .with_context(|| format!("spawn {}", mur_bin.display()))?;
    let pid = child.id();
    launched.insert(d.fleet.clone());
    // Detached; reap on a thread so it never lingers as a zombie. The run is
    // bounded by the fleet's limits and `mur fleet stop`, not by this daemon.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok((router, pid))
}

fn write_record(
    path: &Path,
    req: &FleetDispatchRequest,
    router: Option<String>,
    status: FleetDispatchStatus,
    reason: Option<String>,
    pid: Option<u32>,
) -> anyhow::Result<()> {
    let record = FleetDispatchRecord {
        run_id: req.dispatch.run_id.clone(),
        fleet: req.dispatch.fleet.clone(),
        dispatched_by: req.dispatch.requested_by.clone(),
        router,
        status,
        reason,
        pid,
        decided_at: chrono::Utc::now(),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&record)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
#[path = "fleet_dispatch_tests.rs"]
mod tests;
