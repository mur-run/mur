//! Who may run what: the config allowlist and the live-run slot.

/// Keep this in step with `mur_core::cmd::fleet::progress::STALE_AFTER_SECS`.
const PROGRESS_STALE_AFTER_SECS: u64 = 600;

/// Return the active run id when this fleet's single progress slot still
/// describes a fresh, unfinished run. Corrupt or old files are inert.
pub fn live_run_id(mur_home: &std::path::Path, fleet: &str) -> Option<String> {
    let path = mur_common::paths::fleet_state_dir(mur_home, fleet)
        .join(mur_common::paths::FLEET_PROGRESS_FILE);
    let body = std::fs::read(&path).ok()?;
    let progress: serde_json::Value = serde_json::from_slice(&body).ok()?;
    if !progress.get("finished_at")?.is_null() {
        return None;
    }
    let age = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .unwrap_or_default()
        .as_secs();
    (age <= PROGRESS_STALE_AFTER_SECS)
        .then(|| progress.get("run_id")?.as_str().map(str::to_owned))
        .flatten()
}

/// Is `agent` allowed to run `fleet` per the global config? Deny-by-default:
/// missing section or empty lists deny everything.
pub fn allowed(cfg: &mur_common::config::FleetRunConfig, agent: &str, fleet: &str) -> bool {
    cfg.agents.iter().any(|a| a == agent) && cfg.fleets.iter().any(|f| f == fleet)
}

/// Does `cfg` allow `agent` to run ANY fleet? Used at tool registration (on
/// the pre-seal boot snapshot, #1796) so unauthorized agents never see it.
pub fn enabled_in(cfg: &mur_common::config::FleetRunConfig, agent: &str) -> bool {
    cfg.agents.iter().any(|a| a == agent) && !cfg.fleets.is_empty()
}

/// Can a child spawned by `requester`'s runtime sign everything this run
/// writes? That child holds one key, the requester's own. The fleet's router
/// signs the agent events and the control plane signs the `System` ones
/// (`run_paused`, the stop event, HITL requests), so one key covers the run
/// only when the requester is both. Every other run is launched by the
/// daemon, whose child reads keys from disk (#2116, #2081 items 5 and 6).
///
/// The runtime and the daemon both decide with this, so a run one side sends
/// is never a run the other side refuses.
///
/// Names are compared by agent identity, not spelling: another spelling
/// counts only when it resolves to the same directory under `mur_home`
/// ([`mur_common::agent_name::same_agent`]). The channel writer honours a
/// signing handoff by the same rule, so a run judged local here gets the key
/// it was promised, and `Mur` is never taken for `mur` when the two are
/// different agents on a case-sensitive filesystem (#2560).
pub fn runs_locally(mur_home: &std::path::Path, requester: &str, router: &str) -> bool {
    let control = mur_channel::verify::CONTROL_PLANE_AGENT;
    if requester == control && router == control {
        return true;
    }
    runs_locally_among(
        &mur_common::agent_name::agent_dir_names(mur_home),
        requester,
        router,
    )
}

/// [`runs_locally`] against an already-listed set of agent directory names.
pub fn runs_locally_among(names: &[String], requester: &str, router: &str) -> bool {
    use mur_common::agent_name::same_agent;
    same_agent(names, requester, mur_channel::verify::CONTROL_PLANE_AGENT)
        && same_agent(names, router, requester)
}

/// Does `members` name `requester`, by agent identity rather than spelling?
/// The self-delegation guard: a fleet listing its own trigger agent would
/// delegate the goal back to the caller already waiting on it. Same identity
/// rule as [`runs_locally`], so `Mur` and `mur` count as one agent only when
/// they resolve to the same directory in `names` (#2677).
///
/// `names` is [`mur_common::agent_name::agent_dir_names`], which is empty
/// when `agents/` cannot be listed. Then only an identical spelling matches:
/// a member spelled `Mur` no longer stops `mur`. That relies on the listing
/// being readable wherever this runs. The daemon runs unsandboxed; a sealed
/// runtime gets `agents/` as a whole-tree read grant on every backend
/// (`sandbox::policy::build`, the peer public-key grant), and macOS reads are
/// allow-default. [`runs_locally`] already depends on the same listing.
/// Callers list once and pass the result to both predicates.
pub fn lists_requester_among(names: &[String], members: &[String], requester: &str) -> bool {
    members
        .iter()
        .any(|m| mur_common::agent_name::same_agent(names, m, requester))
}
