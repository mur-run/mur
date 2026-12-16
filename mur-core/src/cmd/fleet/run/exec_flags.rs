/// Tier 1 worktree execution is gated (experimental, default OFF). When set,
/// a fleet that has a `parallel:` block fans each track into its own git
/// worktree instead of broadcasting to members in the shared checkout.
pub const EXEC_FLAG_ENV: &str = "MUR_PARALLEL_EXEC";

/// What a launcher sets [`EXEC_FLAG_ENV`] to when the run it starts must not
/// take the worktree path. An explicit value, not an absent variable: `mur`
/// loads `~/.mur/.env` at startup, and that fills in only what is not set.
pub const EXEC_FLAG_OFF: &str = "0";

// `pub` only so the binary's tests (`main.rs`) can reach it; not API.
#[doc(hidden)]
pub fn parallel_exec_enabled(force: bool) -> bool {
    force || std::env::var(EXEC_FLAG_ENV).as_deref() == Ok("1")
}

/// Does a one-shot run of `fleet` fan its tracks into git worktrees? The run
/// asks this to pick its path, and the daemon asks it to refuse that run for
/// a sandboxed requester (`mur-daemon/src/fleet_dispatch.rs`): one rule, so
/// the refusal cannot drift from what the run does.
pub fn takes_worktree_path(fleet: &mur_common::fleet::Fleet, force: bool) -> bool {
    parallel_exec_enabled(force) && fleet.parallel.is_some()
}

/// Concurrency cap for the fan-out — closes the unbounded-spawn gap documented
/// on `DagExecOptions::max_concurrency` (N worktree agents must not cascade past
/// API rate limits). At most `cores-2`, never below 1, never above the step count.
/// Default bound on simultaneous DELEGATE steps.
///
/// `fanout_cap` bounds CPU, which is the right resource for worktree tracks
/// (each one compiles). A delegated step compiles nothing: it is another
/// agent's turn against the same local model gateway and the same upstream
/// quota, so a CPU-shaped cap does not bound what actually saturates. Left
/// uncapped, a six-member fleet dialed at once and every step died — two on
/// local connect refusals, four hung until the step gave up, upstream 429s
/// throughout, and not one recorded reason (fleet develop-rust, 2026-09-09).
pub(super) const DEFAULT_DELEGATE_FANOUT: usize = 3;

/// Env override for `DEFAULT_DELEGATE_FANOUT`. A bigger local gateway or a
/// higher upstream tier can afford more; `0` and garbage fall back to the
/// default rather than to "unbounded", because unbounded is the bug.
pub(super) const FANOUT_ENV: &str = "MUR_FLEET_FANOUT";

pub(super) fn delegate_fanout(n_steps: usize) -> usize {
    let want = std::env::var(FANOUT_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_DELEGATE_FANOUT);
    want.min(n_steps.max(1)).max(1)
}

pub(super) fn fanout_cap(n_steps: usize) -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    n_steps.min(cores.saturating_sub(2).max(1)).max(1)
}
