//! Cancel text for a one-shot `mur fleet run` (running-job cancel design §6).
//!
//! The one-shot run hands the DAG the same halt signal the loop does
//! ([`super::control::halt_signal`]): the kill-switch first, then a cancel
//! naming the run's job, then the cost cap it wraps. The latch says whether
//! a cancel is what the executor halted on; this module turns that into the
//! job's `error` text.

/// The job's `error` when `mur fleet cancel` ended it. Shared with the loop,
/// so both surfaces say the same thing.
pub(super) const CANCEL_JOB_ERROR: &str = "canceled by `mur fleet cancel`";

/// The halt a one-shot run hands the DAG: the kill-switch, a cancel naming
/// `job_id`, then the cost cap, which is wrapped, not replaced. No pause half:
/// a one-shot run has no checkpoint to resume from. `job_id: None` (a run
/// with no queued job) can never be cancelled.
pub(super) fn one_shot_halt(
    mur_home: &std::path::Path,
    name: &str,
    run_id: &str,
    job_id: Option<&str>,
    budget: Option<&std::sync::Arc<super::oneshot_budget::OneShotBudget>>,
) -> (
    crate::executor::dag::HaltSignal,
    super::control::CancelLatch,
) {
    let scope = super::control::HaltScope {
        run_id,
        job_id,
        pausable: false,
        inner: budget.map(|b| b.halt_signal()),
    };
    super::control::halt_signal(mur_home, name, scope)
}

/// Who stopped a one-shot run: the operator's cancel, the cost cap (#2083),
/// or the kill-switch. `cancelled` comes from the latch, read only while the
/// kill-switch is not engaged (Stop outranks Cancel), and the latch is set
/// only when the cancel decided the halt, so a cap that halted first keeps
/// its own text.
pub(super) fn stop_text(
    budget: Option<&super::oneshot_budget::OneShotBudget>,
    cancelled: bool,
) -> String {
    if cancelled {
        return CANCEL_JOB_ERROR.to_string();
    }
    match budget.filter(|b| b.tripped()) {
        Some(b) => b.stop_reason(),
        None => "stopped by `mur fleet stop`".to_string(),
    }
}

#[cfg(test)]
#[path = "cancel_tests.rs"]
mod tests;
